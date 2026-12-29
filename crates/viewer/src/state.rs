//! The application state: one entity that both panes observe.
//!
//! [`AppState`] owns the folders asked for, the explorer engine over the
//! ones on screen, the file on the stage (`current`), the keyboard focus
//! row and the filter asked for. Views read it in `render` and change it
//! only through its methods, each of which notifies once.
//!
//! The folders and their order live in `state/folders.rs`, scanning them
//! in `state/scan.rs`, browsing one whose first scan is slow in
//! `state/browse.rs`, following them on disk in `state/watch.rs`, moving
//! over the rows in `state/rows.rs`, checks and the stage in
//! `state/checks.rs`, the gallery and which of the stage's views shows in
//! `state/gallery.rs`, the stage's history for Back and Forward in
//! `state/history.rs`, filtering in `state/filter.rs`, and restoring a
//! saved view in `state/restore.rs`.

mod browse;
mod checks;
mod file_ops;
mod filter;
mod folders;
mod follow;
mod gallery;
mod history;
mod restore;
mod rows;
mod scan;
mod watch;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use explorer::{Explorer, HeldNode, IdMap, KindFilter, NodeId, Sort, Tree};
use gpui_kit::component::history::History;
use gpui_kit::{Context, EventEmitter, Result, Task};

use crate::file_ops::{ClipboardBackend, FileClipboard, TrashBackend, UndoStack};
use crate::persist::{SavedConcept, SavedSmartView, SavedView};
pub use file_ops::SLOW_DELETE;
pub(crate) use file_ops::{DeleteVerb, FileOpRequest};
use folders::{AskedFiles, Folder, PendingOpens, Places};
pub use follow::FOLLOW_SETTLE_DELAY;
pub use gallery::{
    FolderLayout, StageView, TILE_SIZE_DEFAULT, TILE_SIZE_MAX, TILE_SIZE_MIN, TileCrop,
};
pub(crate) use gallery::{TileMotion, clamp_tile_size, tile_after};
pub(crate) use history::SearchRecipe;
use history::{Record, Step};
use restore::Pending;
use watch::Watching;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WelcomeTips {
    #[default]
    Show,
    Hidden,
}

impl WelcomeTips {
    #[must_use]
    pub const fn is_shown(self) -> bool {
        matches!(self, Self::Show)
    }

    #[must_use]
    pub const fn is_hidden(self) -> bool {
        matches!(self, Self::Hidden)
    }

    #[must_use]
    pub const fn toggled(self) -> Self {
        match self {
            Self::Show => Self::Hidden,
            Self::Hidden => Self::Show,
        }
    }
}

/// What the app shows when it starts.
#[derive(Debug)]
pub enum Launch {
    /// No folder: the explorer offers "Add Folder".
    Empty,
    /// Scan these folders, each a top-level folder, in this order. A file
    /// among them shows where a folder lists it, or as a row of its own.
    Folders(Vec<PathBuf>),
    /// Show a tree that is already built, such as a `Tree::from_paths`
    /// fixture, as it is: its top-level entries are the top rows. Nothing
    /// touches the disk; refreshing does nothing.
    Tree(Arc<Tree>),
}

/// What an [`AppState`] brings back from a saved state, and whether it
/// follows its folders on disk.
#[derive(Clone, Debug, Default)]
pub struct StateOptions {
    /// A saved view of the folders `launch` opens. Its filter and Show
    /// ignored apply from the start, each folder's open folders and checks
    /// when that folder's first scan lands, and the sort, the file on the
    /// stage and the top row as the folders land.
    pub view: Option<SavedView>,
    /// The preferred folder layout, including for newly opened folders.
    pub folder_layout: FolderLayout,
    /// The preferred minimum tile width for gallery and folder grids.
    pub tile_size: Option<f32>,
    /// The preferred thumbnail crop mode for gallery and folder grids.
    pub tile_crop: TileCrop,
    /// Rescan a folder when something under it changes on disk.
    pub watch: bool,
    /// Ignore changes under these paths, including the app’s state and search storage.
    pub quiet: Vec<PathBuf>,
    /// Local storage for validated directory listings on SMB volumes.
    pub scan_cache: Option<PathBuf>,
    /// Pinned semantic Smart Views restored into the sidebar (`STR-69`).
    pub smart_views: Vec<SavedSmartView>,
    /// Saved Personal Concepts restored into the sidebar (`STR-106`).
    pub concepts: Vec<SavedConcept>,
    pub trash_backend: TrashBackend,
    pub clipboard_backend: ClipboardBackend,
    pub welcome_tips: WelcomeTips,
}

/// Where the folders' scans stand.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScanStatus {
    /// No scan is running.
    Idle,
    /// A scan is running; `slow` once one has taken longer than 200 ms.
    Scanning {
        /// Whether to show the progress bar.
        slow: bool,
    },
}

/// A keyboard movement over the rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Motion {
    /// This many rows up, stopping at the first.
    Up(usize),
    /// This many rows down, stopping at the last.
    Down(usize),
    /// The first row.
    First,
    /// The last row.
    Last,
}

/// A row as one frame drew it: where, and which node. Input reaches a
/// frame's listeners before the next frame is drawn, so by then the rows may
/// have changed; [`AppState`] acts on a drawn row only while it is still
/// that row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DrawnRow {
    pub(crate) ix: usize,
    pub(crate) node: HeldNode,
}

/// What a pointer press or an assistive-technology action asks of a row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RowAction {
    /// A single click previews the entry and keeps focus in the sidebar.
    Show,
    /// Double-click to open and expand a folder.
    Open,
    /// A press on the checkbox, or ⌘/Ctrl-click on a row.
    ToggleCheck,
    /// Shift-click on a row: checks the visible range from the anchor.
    RangeCheck,
    /// A press on the chevron, or Expand or Collapse from assistive
    /// technology.
    ToggleOpen,
    /// A press on a top-level folder's remove button.
    Remove,
}

/// What [`AppState`] tells its views besides "something changed".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StateEvent {
    /// The rows were rebuilt by a command, not by a key on one row: a filter
    /// landed, folders opened or closed together, the sort or the tree
    /// changed. The tree keeps the focus row on screen.
    RowsReplaced,
    /// The stage moved to another file by its own keys, or a tile opened
    /// one. The tree scrolls that file's row into view if it is a row, and
    /// opens no folder.
    CurrentMoved,
    /// The gallery's focus moved to a tile the gallery should scroll into
    /// view: back from the file view or a presentation, or a check changed.
    RevealTile,
    /// A saved view was restored, or a launch settled: the tree scrolls
    /// this row to its top.
    TopRow(usize),
    /// A folder was rescanned, taken in or removed while the app runs. The
    /// row that was at the top, if it is still a row, moved from the first
    /// index to the second: the tree keeps it where it was, sub-row offset
    /// and all. A focus row that was on screen stays on screen.
    RowsMoved {
        /// The top row's index before and after.
        top: Option<(usize, usize)>,
        /// How many rows there were before.
        rows_before: usize,
        /// The focus row's index before.
        focus_before: Option<usize>,
    },
    /// A folder was asked for: added, open already, or waiting for the
    /// folder it is inside. The window shows the explorer. A launch's
    /// folders emit it before the window listens.
    FolderAdded,
    /// Global Stage Search was opened or re-invoked (`⌘K`): focus the search input.
    SearchOpened,
    /// Cross-modal "Find Similar" was invoked on a file: seed Stage Search with it.
    FindSimilarRequested,
    /// Back/Forward navigation restored a different Stage Search.
    SearchRestored,
    /// A pinned Smart View was activated from the sidebar: restore query, seeds, and filters.
    SmartViewRequested,
    ConceptRequested,
    /// Deferred launch restore updated the sidebar filter query out-of-band.
    FilterSynced,
    InlineRenamePending,
}

/// What the tree showed before a change of folders: see
/// [`StateEvent::RowsMoved`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct Before {
    top: Option<(usize, HeldNode)>,
    rows: usize,
    focus: Option<usize>,
}

/// Matched document location carried from Stage Search to jump directly to
/// the matched line/span when the file opens on the Stage.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PendingMatch {
    pub(crate) path: PathBuf,
    pub(crate) snippet: crate::search::Snippet,
}

/// Matched millisecond timestamp carried from Stage Search to seek directly
/// into an audio or video file when it opens on the Stage.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PendingSeek {
    pub(crate) path: PathBuf,
    pub(crate) timestamp_ms: u64,
}

/// Active semantic query vector carried from Stage Search to compute a
/// sub-file relevance sparkline when opening an Audio, Video, or Text hit.
#[derive(Clone, Debug)]
pub(crate) struct PendingHeatmap {
    pub(crate) path: PathBuf,
    pub(crate) query_vector: Arc<[f32]>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum InspectorPanel {
    #[default]
    Closed,
    Open,
}

/// The application state. See the module docs.
pub struct AppState {
    /// Every folder asked for, in the order added: being scanned, on
    /// screen, or unreadable.
    folders: Vec<Folder>,
    places: Places,
    /// The key the next folder takes.
    next_key: u64,
    /// The tree of the folders on screen; `None` before the first lands.
    explorer: Option<Explorer>,
    /// The file on the stage.
    current: Option<HeldNode>,
    /// Which of the stage's views shows: the gallery or the file.
    view: StageView,
    folder_layout: FolderLayout,
    tile_size: f32,
    tile_crop: TileCrop,
    fragment: Option<String>,
    pending_link: Option<folders::PendingLink>,
    pending_match: Option<PendingMatch>,
    pending_seek: Option<PendingSeek>,
    pending_heatmap: Option<PendingHeatmap>,
    /// What Stage Search searches for and how, mirrored for navigation
    /// history.
    search_recipe: SearchRecipe,
    pending_recipe: Option<SearchRecipe>,
    /// Example seeds queued by `find_similar` / `find_similar_with_seeds` for `StageSearch` to pick up.
    pending_similar: Option<Vec<crate::search::SeedTerm>>,
    /// Pinned semantic Smart Views displayed in the Explorer sidebar (`STR-69`).
    smart_views: Vec<SavedSmartView>,
    /// Queued Smart View activation for `StageSearch` to apply.
    pending_smart_view: Option<SavedSmartView>,
    concepts: Vec<SavedConcept>,
    pending_concept: Option<String>,
    /// Whether the collapsible Related rail is open beside the Stage file view.
    related_open: bool,
    inspector: InspectorPanel,
    /// The tile with keyboard focus in the gallery, by node.
    tile: Option<HeldNode>,
    /// Where `tile` was last seen in the gallery: where its focus goes if
    /// its file goes.
    tile_at: usize,
    gallery_order: Option<Vec<HeldNode>>,
    /// Counts changes to the gallery other than a new tree: the checks and
    /// the order.
    gallery_changes: u64,
    /// What the stage showed, for Back and Forward.
    history: History<Step>,
    /// The keyboard focus row, by node so it survives row changes. Always a
    /// row on screen, or `None` when there are no rows.
    focus: Option<HeldNode>,
    /// Where `focus` was last seen in the rows; checked before use.
    focus_row: usize,
    /// How many files are checked, kept so a frame need not count them.
    selected: usize,
    /// The row from which Shift-click extends a range selection.
    selection_anchor: Option<HeldNode>,
    presenting: bool,
    /// The filter text asked for, as typed. The tree shows it once its
    /// background job lands.
    query: String,
    /// The kind asked for.
    kind: KindFilter,
    /// The sort, kept here too so it outlasts a tree with no folder.
    sort: Sort,
    /// The running filter job. Replacing it drops the previous one.
    filter_task: Option<Task<Result<()>>>,
    /// Whether scans list the files the ignore rules would leave out.
    show_ignored: bool,
    /// How many scans have started, across folders; each scan's number.
    scans: u64,
    /// Files asked for, grouped by the call that asked: each call's files
    /// wait for trees that list them, to show together.
    asked_files: Vec<AskedFiles>,
    /// Background path-resolution state for launch, folder-add, and drop paths.
    pending_opens: PendingOpens,
    /// The parts of a saved view that wait for the folders to land.
    restore: Option<Pending>,
    /// The saved top row, waiting for sizes before a Size sort settles.
    restore_top: Option<PathBuf>,
    /// How to follow the folders on disk; `None` does not.
    watching: Option<Watching>,
    follow: Option<follow::FollowState>,
    scan_cache: Option<PathBuf>,
    /// Which row is at the top of the tree's scroll, given how many rows
    /// there are: a probe the tree view hands over, so a change of folders
    /// can keep that row at the top, and a save can name it.
    top_row: Option<TopRowProbe>,
    file_clipboard: Option<FileClipboard>,
    clipboard_generation: u64,
    undo_stack: UndoStack,
    recent_move_destinations: Vec<PathBuf>,
    compare_items: Vec<PathBuf>,
    compare_total: usize,
    trash_backend: TrashBackend,
    clipboard_backend: ClipboardBackend,
    pending_focus_path: Option<PathBuf>,
    pending_inline_rename: Option<PathBuf>,
    in_flight_deletes: Vec<file_ops::PendingDelete>,
    completed_deletes: Vec<file_ops::CompletedDelete>,
    next_delete_op_id: u64,
    deleted_rev: u64,
    mutation_rev: u64,
    last_listed_mutation: HashMap<PathBuf, u64>,
    welcome_tips: WelcomeTips,
}

/// See [`AppState::probe_top_row`].
pub(crate) type TopRowProbe = Rc<dyn Fn(usize) -> Option<usize>>;

impl std::fmt::Debug for AppState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppState")
            .field("folders", &self.folders)
            .field("explorer", &self.explorer)
            .field("current", &self.current)
            .field("view", &self.view)
            .field("tile", &self.tile)
            .field("focus", &self.focus)
            .field("selected", &self.selected)
            .field("presenting", &self.presenting)
            .field("query", &self.query)
            .field("kind", &self.kind)
            .field("show_ignored", &self.show_ignored)
            .field("scans", &self.scans)
            .finish_non_exhaustive()
    }
}

/// Authoritative listings, shared with the content indexer after the explorer accepts them.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum LibraryChange {
    Listed(PathBuf),
    Unavailable(PathBuf),
    Removed(PathBuf),
}
impl LibraryChange {
    fn listed(tree: &Tree, readable: bool, cx: &mut Context<AppState>) {
        cx.emit(if readable {
            Self::Listed(tree.root_path().to_owned())
        } else {
            Self::Unavailable(tree.root_path().to_owned())
        });
    }
}
impl EventEmitter<LibraryChange> for AppState {}
impl EventEmitter<StateEvent> for AppState {}

impl AppState {
    /// Creates the state and starts whatever `launch` asks for. Nothing is
    /// restored and no folder is followed on disk.
    pub fn new(launch: Launch, cx: &mut Context<Self>) -> Self {
        Self::with_options(launch, StateOptions::default(), cx)
    }

    /// Creates the state, restoring and following as `options` say, and
    /// starts whatever `launch` asks for.
    pub fn with_options(launch: Launch, options: StateOptions, cx: &mut Context<Self>) -> Self {
        let mut state = Self {
            folders: Vec::new(),
            places: Places::default(),
            next_key: 0,
            explorer: None,
            current: None,
            view: StageView::File,
            folder_layout: options.folder_layout,
            tile_size: options.tile_size.map_or(TILE_SIZE_DEFAULT, clamp_tile_size),
            tile_crop: options.tile_crop,
            fragment: None,
            pending_link: None,
            pending_match: None,
            pending_seek: None,
            pending_heatmap: None,
            search_recipe: SearchRecipe::default(),
            pending_recipe: None,
            pending_similar: None,
            smart_views: options.smart_views,
            pending_smart_view: None,
            concepts: options.concepts,
            pending_concept: None,
            related_open: false,
            inspector: InspectorPanel::Closed,
            tile: None,
            tile_at: 0,
            gallery_order: None,
            gallery_changes: 0,
            history: History::new(),
            focus: None,
            focus_row: 0,
            selected: 0,
            selection_anchor: None,
            presenting: false,
            query: String::new(),
            kind: KindFilter::All,
            sort: Sort::default(),
            filter_task: None,
            show_ignored: false,
            scans: 0,
            asked_files: Vec::new(),
            pending_opens: PendingOpens::default(),
            restore: None,
            restore_top: None,
            scan_cache: options.scan_cache,
            watching: options.watch.then_some(Watching {
                quiet: options.quiet,
            }),
            follow: None,
            top_row: None,
            file_clipboard: None,
            clipboard_generation: 0,
            undo_stack: UndoStack::default(),
            recent_move_destinations: Vec::new(),
            compare_items: Vec::new(),
            compare_total: 0,
            trash_backend: options.trash_backend,
            clipboard_backend: options.clipboard_backend,
            pending_focus_path: None,
            pending_inline_rename: None,
            in_flight_deletes: Vec::new(),
            completed_deletes: Vec::new(),
            next_delete_op_id: 0,
            deleted_rev: 0,
            mutation_rev: 0,
            last_listed_mutation: HashMap::new(),
            welcome_tips: if matches!(launch, Launch::Empty) {
                options.welcome_tips
            } else {
                WelcomeTips::Hidden
            },
        };
        // The filter and the rules apply to the first scans already.
        let waiting = options.view.map(|view| state.take_view(view));
        match launch {
            Launch::Empty => {}
            Launch::Folders(folders) => {
                // The launch settles once every folder is on screen: at
                // its saved top row, or at the top.
                state.restore.get_or_insert_with(Pending::default);
                state.open_launch_paths(folders, waiting.unwrap_or_default(), cx);
            }
            Launch::Tree(tree) => {
                state.show_tree(tree);
                for folder in waiting.unwrap_or_default() {
                    state.restore_folder(&folder);
                }
                state.landed(cx);
            }
        }
        state
    }

    // Reading

    /// The explorer engine, once a tree is on screen.
    #[must_use]
    pub fn explorer(&self) -> Option<&Explorer> {
        self.explorer.as_ref()
    }

    /// Where the folders' scans stand: scanning while any is, slow when
    /// any is slow.
    #[must_use]
    pub fn status(&self) -> ScanStatus {
        let mut status = ScanStatus::Idle;
        for folder in &self.folders {
            match (folder.status(), &status) {
                (ScanStatus::Scanning { slow: true }, _) => return folder.status(),
                (scanning @ ScanStatus::Scanning { .. }, ScanStatus::Idle) => status = scanning,
                _ => {}
            }
        }
        if status == ScanStatus::Idle && self.has_pending_opens() {
            return ScanStatus::Scanning { slow: false };
        }
        status
    }

    /// Whether no folder is open or being opened: the "Add Folder" state.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.folders.is_empty() && self.explorer.is_none() && !self.has_pending_opens()
    }

    #[must_use]
    pub fn welcome_tips(&self) -> WelcomeTips {
        self.welcome_tips
    }

    pub fn set_welcome_tips(&mut self, tips: WelcomeTips, cx: &mut Context<Self>) {
        if self.welcome_tips != tips {
            self.welcome_tips = tips;
            cx.notify();
        }
    }

    pub fn toggle_welcome_tips(&mut self, cx: &mut Context<Self>) {
        self.welcome_tips = self.welcome_tips.toggled();
        cx.notify();
    }

    /// The file on the stage.
    #[must_use]
    pub fn current(&self) -> Option<HeldNode> {
        self.current
    }

    pub(crate) fn current_node(&self) -> Option<(&Explorer, NodeId<'_>)> {
        let explorer = self.explorer.as_ref()?;
        Some((explorer, explorer.tree().node(self.current?)?))
    }

    pub(crate) fn tree_stamp(&self) -> u64 {
        self.explorer.as_ref().map_or(0, |e| e.tree().stamp())
    }

    /// The tree on screen and the file on the stage: while this stays the
    /// same, so does what the stage shows.
    pub(crate) fn staged(&self) -> (u64, Option<HeldNode>) {
        (self.tree_stamp(), self.current)
    }

    /// Where the file on the stage sits in the gallery, counting from 1,
    /// and how many files the gallery holds: "2 / 3". `None` when the file
    /// is not checked. Cheap enough for every change to the state.
    #[must_use]
    pub fn position(&self) -> Option<(usize, usize)> {
        let explorer = self.explorer.as_ref()?;
        if self.view == StageView::FolderFile {
            return None;
        }
        let current = self.current?;
        if let Some(order) = self.gallery_order_live() {
            let at = order.iter().position(|&h| h == current)?;
            return Some((at + 1, order.len()));
        }
        let at = explorer.gallery_position(explorer.tree().node(current)?)?;
        Some((at + 1, explorer.gallery_len()))
    }

    /// The keyboard focus row's node.
    #[must_use]
    pub fn focus(&self) -> Option<HeldNode> {
        self.focus
    }

    /// The path a command about one file or folder acts on: the file on
    /// the stage when `on_stage`, or the gallery's focused tile there, and
    /// the focus row otherwise; either when the other is missing.
    #[must_use]
    pub fn pointed(&self, on_stage: bool) -> Option<PathBuf> {
        let node = if on_stage {
            self.tile
                .filter(|_| self.shows_gallery())
                .or(self.current)
                .or(self.focus)
        } else {
            self.focus.or(self.current)
        }?;
        let tree = self.explorer.as_ref()?.tree();
        Some(tree.abs_path(tree.node(node)?))
    }

    /// The keyboard focus row's index in the rows. Linear in the rows only
    /// when the rows changed since focus last moved.
    #[must_use]
    pub fn focus_index(&self) -> Option<usize> {
        let explorer = self.explorer.as_ref()?;
        let focus = explorer.tree().node(self.focus?)?;
        if explorer.rows().get(self.focus_row) == Some(&focus) {
            Some(self.focus_row)
        } else {
            explorer.row_of(focus)
        }
    }

    /// How many files are checked, hidden ones included. Constant time.
    #[must_use]
    pub fn selected_count(&self) -> usize {
        self.selected
    }

    /// Canonical paths of all checked files, in gallery display order.
    #[must_use]
    pub(crate) fn selected_paths(&self) -> Vec<PathBuf> {
        let Some(explorer) = self.explorer.as_ref() else {
            return Vec::new();
        };
        let tree = explorer.tree();
        explorer.gallery().map(|id| tree.abs_path(id)).collect()
    }

    /// How many scans have started, across folders, the first included: a
    /// probe for tests of live refresh.
    #[must_use]
    pub fn scans(&self) -> u64 {
        self.scans
    }

    /// Whether the presentation is showing: the stage alone, fullscreen.
    #[must_use]
    pub fn is_presenting(&self) -> bool {
        self.presenting
    }

    /// The name of a node, for the stage.
    #[must_use]
    pub fn name(&self, node: HeldNode) -> Option<&str> {
        let tree = self.explorer.as_ref()?.tree();
        Some(tree.name(tree.node(node)?))
    }

    /// Takes the tree view's probe of the row at the top of its scroll.
    pub(crate) fn probe_top_row(&mut self, probe: TopRowProbe) {
        self.top_row = Some(probe);
    }

    // Shared steps

    /// The row at the top of the tree's scroll and its node, if the tree
    /// view has laid it out.
    fn top_row(&self) -> Option<(usize, HeldNode)> {
        let explorer = self.explorer.as_ref()?;
        let rows = explorer.rows();
        let at = (self.top_row.as_ref()?)(rows.len())?;
        Some((at, explorer.tree().hold(*rows.get(at)?)))
    }

    /// What the tree shows now, before a change of folders.
    fn before(&self) -> Before {
        Before {
            top: self.top_row(),
            rows: self
                .explorer
                .as_ref()
                .map_or(0, |explorer| explorer.rows().len()),
            focus: self.focus_index(),
        }
    }

    /// After a change of folders, given what the tree showed `before` and
    /// the old-to-new `map`: while a launch or a saved view settles,
    /// [`AppState::landed`]; otherwise the views hear which way the rows
    /// moved, so the tree keeps what was on screen.
    fn landed_keeping(&mut self, before: Before, map: &IdMap, cx: &mut Context<Self>) {
        if self.restore.is_some() || self.restore_top.is_some() {
            return self.landed(cx);
        }
        self.settle_focus();
        self.record(Record::Replace);
        let top = before.top.and_then(|(from, node)| {
            let explorer = self.explorer.as_ref()?;
            let to = explorer.row_of(explorer.tree().node(map.get(node)?)?)?;
            Some((from, to))
        });
        cx.emit(StateEvent::RowsMoved {
            top,
            rows_before: before.rows,
            focus_before: before.focus,
        });
        cx.notify();
    }

    fn carry(&mut self, map: &IdMap, current: Option<HeldNode>) {
        self.current = current;
        self.focus = self.focus.and_then(|focus| map.get(focus));
        self.tile = self.tile.and_then(|tile| map.get(tile));
        self.gallery_order = self.gallery_order.take().and_then(|order| {
            let mapped: Vec<HeldNode> = order.into_iter().filter_map(|n| map.get(n)).collect();
            (!mapped.is_empty()).then_some(mapped)
        });
        self.selection_anchor = None;
        for op in &mut self.in_flight_deletes {
            op.carry(map);
        }
    }

    fn set_focus(&mut self, node: HeldNode, row: usize) {
        self.focus = Some(node);
        self.focus_row = row;
    }

    fn is_on_screen(&self, node: HeldNode) -> bool {
        let explorer = self.explorer.as_ref();
        explorer.is_some_and(|e| e.tree().node(node).is_some())
    }

    pub(crate) fn node_on_disk(&self, path: &Path) -> Option<HeldNode> {
        let tree = self.explorer.as_ref()?.tree();
        Some(tree.hold(tree.find_abs(path)?))
    }
}

//! The stage’s virtualized gallery and folder list. Both folder layouts use
//! the open directory’s filtered children. The checked gallery uses gallery order.
//!
//! One GPUI `uniform_list` of rows of tiles, inside a `container_query` that
//! hands it the pane's size: the columns, the tiles' size and the rows'
//! height follow from the width (`gallery/grid.rs`), so the list builds
//! only the rows on screen, whatever the number of files. Each frame asks
//! the engine for the files from the first row's first tile on.
//!
//! What a tile shows is read on the background executor
//! (`gallery/read.rs`), nearest the viewport first: the rows drawn, then
//! the row below and the row above. At most four reads run at once: a read
//! holds its slot until it ends. A read for a tile that leaves those rows,
//! or for any tile while the gallery is hidden, is told to stop, which it
//! does before reading a picture whole and before decoding it; a decode
//! already under way runs to its end, in its slot. Results go to a cache
//! of their own with a byte budget (`gallery/thumbs.rs`).
//!
//! Keyboard focus stays on the stage, which declares the `Gallery` key
//! context while the gallery shows and hands its keys here. The tile with
//! focus is the state's; the gallery keeps it on screen and draws its
//! ring after a key press, until a pointer press.

pub(crate) mod disk_cache;
pub(crate) mod grid;
pub(crate) mod read;
pub(crate) mod thumbs;
mod tile;

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::folder::{self, Folder};
use super::grouping::{
    ResultGrouping, StackEntry, TopicSection, build_stacked_order, build_topic_sections,
};
use crate::columns::{self, Columns};
use crate::search::graph::load_scope_centroids;
use crate::search::slab::CentroidItem;
use crate::state::{FolderLayout, StageView, TILE_SIZE_MAX, TILE_SIZE_MIN, TileCrop, tile_after};
use explorer::{Explorer, Kind, NodeId, Sort};
use gpui_kit::assets::IconName as Icons;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::slider::{SliderEvent, SliderState};
use gpui_kit::component::{ActiveTheme as _, Icon, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, FocusHandle, FontWeight, IntoElement,
    ParentElement as _, Render, Role, ScrollStrategy, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, SvgRenderer, Task,
    TestSupportExt as _, UniformListScrollHandle, Window, container_query, div, point, prelude::*,
    px, uniform_list,
};

use crate::state::{AppState, StateEvent, TileMotion};
use crate::theme::TABULAR_FIGURES;

use super::Load;
use super::load::Stamp;
use grid::{GAP, Grid};
use read::Read;
use thumbs::{Reading, THUMBNAIL_BYTES, Thumbs};
use tile::{Focus, Tile};

/// Reads that run at once: enough to keep the cores busy, few enough that
/// the pictures decoding whole at the same time stay a few hundred
/// megabytes.
const LOADS: usize = 4;

/// What the gallery draws from the state: it redraws when this changes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Seen {
    shows: bool,
    folder_layout: Option<FolderLayout>,
    version: (u64, u64),
    current: Option<NodeId>,
    tile: Option<NodeId>,
    sort: Sort,
    tile_size_px: u16,
    tile_crop: TileCrop,
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "tile_size is clamped to 120..=320"
)]
fn tile_size_key(size: f32) -> u16 {
    size.round().clamp(TILE_SIZE_MIN, TILE_SIZE_MAX) as u16
}

impl Seen {
    fn of(state: &AppState) -> Self {
        Self {
            shows: state.shows_gallery(),
            folder_layout: (state.stage_view() == StageView::Folder).then(|| state.folder_layout()),
            version: state.gallery_version(),
            current: state.current(),
            tile: state.tile(),
            sort: state.sort(),
            tile_size_px: tile_size_key(state.tile_size()),
            tile_crop: state.tile_crop(),
        }
    }
}

/// What the gallery holds, for tests and probes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GalleryProbe {
    renders: usize,
    columns: usize,
    page: usize,
    drawn: usize,
    thumbnails: usize,
    bytes: usize,
    loading: usize,
    stopping: usize,
    largest: Option<(u32, u32)>,
    fit: (u32, u32),
    budget: usize,
}

impl GalleryProbe {
    /// How many times the gallery has rendered.
    #[must_use]
    pub fn renders(&self) -> usize {
        self.renders
    }

    /// Tiles to a row, as last laid out; 0 before the first layout.
    #[must_use]
    pub fn columns(&self) -> usize {
        self.columns
    }

    /// Whole rows of tiles on screen, as last laid out: a page.
    #[must_use]
    pub fn page(&self) -> usize {
        self.page
    }

    /// How many rows of tiles the last frame built.
    #[must_use]
    pub fn rows_drawn(&self) -> usize {
        self.drawn
    }

    /// How many tiles' content the cache holds.
    #[must_use]
    pub fn thumbnails(&self) -> usize {
        self.thumbnails
    }

    /// How many bytes the tiles' content holds; never more than
    /// [`GalleryProbe::budget`].
    #[must_use]
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// The tiles' byte budget.
    #[must_use]
    pub fn budget(&self) -> usize {
        self.budget
    }

    /// How many reads are under way, those told to stop included: never
    /// more than four.
    #[must_use]
    pub fn loading(&self) -> usize {
        self.loading
    }

    /// How many of the reads under way have been told to stop.
    #[must_use]
    pub fn stopping(&self) -> usize {
        self.stopping
    }

    /// The largest thumbnail held, in device pixels.
    #[must_use]
    pub fn largest(&self) -> Option<(u32, u32)> {
        self.largest
    }

    /// The box a thumbnail is decoded to fit, in device pixels.
    #[must_use]
    pub fn fit(&self) -> (u32, u32) {
        self.fit
    }
}

/// The gallery. See the module docs.
pub(crate) struct Gallery {
    state: Entity<AppState>,
    /// The stage's focus handle, which holds keyboard focus for the
    /// gallery.
    focus: FocusHandle,
    folder: Option<Folder>,
    scroll: UniformListScrollHandle,
    /// The grid as last laid out.
    grid: Option<Grid>,
    /// Scroll the focused tile into view at the next layout.
    reveal: bool,
    /// The focus ring shows: after a key press, until a pointer press.
    ring: bool,
    /// Tile currently under the pointer, for quiet hover checkboxes.
    hovered: Option<NodeId>,
    /// Active hover-scrubbing `(tile_id, frame_index)` for video contact strips.
    scrub: Option<(NodeId, usize)>,
    /// Tile density slider state, synced with `AppState::tile_size`.
    density: Entity<SliderState>,
    /// The rows of tiles the last frame built.
    drawn: Range<usize>,
    thumbs: Thumbs,
    disk_cache: Option<Arc<disk_cache::DiskCache>>,
    audio_engine: crate::audio::AudioEngine,
    audition_path: Option<Arc<Path>>,
    audition_task: Option<Task<()>>,
    /// The reads under way, by file.
    loading: HashMap<Arc<Path>, Load>,
    /// A look at what to read is waiting for the frame to end.
    pump_queued: bool,
    svg: SvgRenderer,
    search_store: Option<PathBuf>,
    search_profile: crate::ModelProfile,
    grouping: ResultGrouping,
    centroids: Arc<HashMap<PathBuf, CentroidItem>>,
    centroid_key: Option<(Vec<PathBuf>, crate::ModelProfile, u64)>,
    centroid_index_rev: u64,
    centroid_gen: u64,
    centroid_task: Option<Task<()>>,
    expanded_stacks: HashSet<usize>,
    collapsed_topics: HashSet<usize>,
    seen: Seen,
    renders: usize,
    _subscriptions: [Subscription; 3],
}

impl std::fmt::Debug for Gallery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Gallery")
            .field("grid", &self.grid)
            .field("thumbs", &self.thumbs)
            .finish_non_exhaustive()
    }
}

impl Gallery {
    pub(crate) fn new(
        state: Entity<AppState>,
        focus: FocusHandle,
        search_store: Option<PathBuf>,
        search_profile: crate::ModelProfile,
        disk_cache: Option<Arc<disk_cache::DiskCache>>,
        audio_engine: crate::audio::AudioEngine,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial_tile_size = state.read(cx).tile_size();
        let density = cx.new(|_| {
            SliderState::new()
                .min(TILE_SIZE_MIN)
                .max(TILE_SIZE_MAX)
                .step(10.0)
                .default_value(initial_tile_size)
        });
        let slider_state = state.clone();
        let subscriptions = [
            // The state changes on every key in the tree; the gallery
            // redraws only when what it shows does.
            cx.observe(&state, |this, state, cx| {
                let seen = Seen::of(state.read(cx));
                if seen != this.seen {
                    // Focus that moved, by whatever means, is kept on screen.
                    if seen.tile != this.seen.tile {
                        this.reveal = true;
                    }
                    if !seen.shows && seen.folder_layout != Some(FolderLayout::Gallery) {
                        // Thumbnails are hidden: their reads stop.
                        for load in this.loading.values() {
                            load.stop.store(true, Ordering::Relaxed);
                        }
                    }
                    this.seen = seen;
                    cx.notify();
                }
            }),
            cx.subscribe(&state, |this, _, event: &StateEvent, cx| {
                if *event == StateEvent::RevealTile {
                    this.reveal = true;
                    cx.notify();
                }
            }),
            cx.subscribe(&density, move |_, _, event: &SliderEvent, cx| {
                if let SliderEvent::Change(value) = *event {
                    slider_state.update(cx, |s, cx| s.set_tile_size(value.end(), cx));
                }
            }),
        ];
        cx.on_release(|this, cx| {
            for image in this.thumbs.drain() {
                cx.drop_image(image, None);
            }
        })
        .detach();
        let seen = Seen::of(state.read(cx));
        Self {
            state,
            focus,
            folder: None,
            scroll: UniformListScrollHandle::new(),
            grid: None,
            reveal: true,
            ring: false,
            hovered: None,
            scrub: None,
            density,
            drawn: 0..0,
            thumbs: Thumbs::with_budget(THUMBNAIL_BYTES),
            disk_cache,
            audio_engine,
            audition_path: None,
            audition_task: None,
            loading: HashMap::new(),
            pump_queued: false,
            svg: cx.svg_renderer(),
            search_store,
            search_profile,
            grouping: ResultGrouping::None,
            centroids: Arc::new(HashMap::new()),
            centroid_key: None,
            centroid_index_rev: 0,
            centroid_gen: 0,
            centroid_task: None,
            expanded_stacks: HashSet::new(),
            collapsed_topics: HashSet::new(),
            seen,
            renders: 0,
            _subscriptions: subscriptions,
        }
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
                    self.invalidate_centroids(cx);
                }
            }
            crate::explorer_panel::IndexEvent::Committed(_)
            | crate::explorer_panel::IndexEvent::Reconciled(_) => {
                self.invalidate_centroids(cx);
            }
            crate::explorer_panel::IndexEvent::StopSearch(_) => {}
        }
    }

    pub(crate) fn set_grouping(&mut self, grouping: ResultGrouping, cx: &mut Context<Self>) {
        if self.grouping != grouping {
            self.grouping = grouping;
            self.expanded_stacks.clear();
            self.collapsed_topics.clear();
            self.scroll = UniformListScrollHandle::new();
            if grouping != ResultGrouping::None {
                self.ensure_centroids_loaded(cx);
            }
            cx.notify();
        }
    }

    fn toggle_stack_expanded(&mut self, stack_id: usize, cx: &mut Context<Self>) {
        if !self.expanded_stacks.remove(&stack_id) {
            self.expanded_stacks.insert(stack_id);
        }
        cx.notify();
    }

    fn toggle_topic_collapsed(&mut self, section_id: usize, cx: &mut Context<Self>) {
        if !self.collapsed_topics.remove(&section_id) {
            self.collapsed_topics.insert(section_id);
        }
        cx.notify();
    }

    fn invalidate_centroids(&mut self, cx: &mut Context<Self>) {
        self.centroid_index_rev = self.centroid_index_rev.wrapping_add(1);
        self.centroid_key = None;
        if self.grouping != ResultGrouping::None {
            self.ensure_centroids_loaded(cx);
        }
    }

    fn ensure_centroids_loaded(&mut self, cx: &mut Context<Self>) {
        let Some(store) = self.search_store.clone() else {
            return;
        };
        let roots = self.state.read(cx).root_folders();
        let profile = self.search_profile;
        let key = (roots.clone(), profile, self.centroid_index_rev);
        if self.centroid_key.as_ref() == Some(&key) {
            return;
        }
        self.centroid_key = Some(key);
        self.centroid_gen += 1;
        let gen_id = self.centroid_gen;
        self.centroid_task = Some(cx.spawn(async move |this, cx| {
            let map = cx
                .background_spawn(async move {
                    let mut map = HashMap::new();
                    for root in &roots {
                        if let Ok(items) =
                            load_scope_centroids(&store, profile, std::slice::from_ref(root), root)
                        {
                            for item in items {
                                map.insert(item.path.clone(), item);
                            }
                        }
                    }
                    map
                })
                .await;
            let _alive = this.update(cx, |this, cx| {
                if this.centroid_gen != gen_id {
                    return;
                }
                this.centroid_task = None;
                this.centroids = Arc::new(map);
                cx.notify();
            });
        }));
    }

    fn collect_item_ids_and_paths(&self, cx: &App) -> (Vec<NodeId>, Vec<PathBuf>) {
        let state = self.state.read(cx);
        let Some(explorer) = state.explorer() else {
            return (Vec::new(), Vec::new());
        };
        let tree = explorer.tree();
        let ids: Vec<NodeId> = Items::new(explorer, self.folder.as_ref()).from(0).collect();
        let paths = ids.iter().map(|&id| tree.abs_path(id)).collect();
        (ids, paths)
    }

    fn compute_stacks(&self, cx: &App) -> (Vec<NodeId>, Vec<StackEntry>) {
        let (ids, paths) = self.collect_item_ids_and_paths(cx);
        let entries = build_stacked_order(&paths, &self.centroids, &self.expanded_stacks);
        (ids, entries)
    }

    fn compute_topics(&self, cx: &App) -> (Vec<NodeId>, Vec<TopicSection>) {
        let (ids, paths) = self.collect_item_ids_and_paths(cx);
        let sections = build_topic_sections(&paths, &self.centroids);
        (ids, sections)
    }

    fn hover(&mut self, id: NodeId, hovered: bool, cx: &mut Context<Self>) {
        let now = match (hovered, self.hovered) {
            (true, _) => Some(id),
            (false, Some(was)) if was == id => None,
            (false, other) => other,
        };
        let scrub_cleared = if !hovered && self.scrub.is_some_and(|(n, _)| n == id) {
            self.scrub = None;
            true
        } else {
            false
        };
        if now != self.hovered || scrub_cleared {
            self.hovered = now;
            cx.notify();
        }
    }

    fn scrub_video(&mut self, id: NodeId, frame_idx: usize, cx: &mut Context<Self>) {
        if self.scrub != Some((id, frame_idx)) {
            self.scrub = Some((id, frame_idx));
            cx.notify();
        }
    }

    /// What the gallery holds, for tests and probes.
    pub(crate) fn probe(&self) -> GalleryProbe {
        GalleryProbe {
            renders: self.renders,
            columns: self.grid.map_or(0, |grid| grid.columns),
            page: self.grid.map_or(0, |grid| grid.page()),
            drawn: self.drawn.len(),
            thumbnails: self.thumbs.len(),
            bytes: self.thumbs.bytes(),
            loading: self.loading.len(),
            stopping: self
                .loading
                .values()
                .filter(|load| load.stop.load(Ordering::Relaxed))
                .count(),
            largest: self.thumbs.largest(),
            fit: self.grid.map_or((0, 0), |grid| grid.thumbnail_box()),
            budget: self.thumbs.budget(),
        }
    }

    /// A change of folder, sort, filter, or layout. Only a different source
    /// starts a fresh scroll position. A refreshed tree can renumber every id.
    pub(super) fn sync_folder(&mut self, previous: (u64, Option<NodeId>), cx: &mut Context<Self>) {
        let state = self.state.read(cx);
        let mut same = false;
        self.folder = state
            .explorer()
            .zip(state.current())
            .filter(|_| state.stage_view() == StageView::Folder)
            .map(|(e, id)| {
                let mut folder = Folder::new(e, id, state.staged().0);
                same = self
                    .folder
                    .as_ref()
                    .is_some_and(|was| folder.carry_focus(was, e));
                if !same
                    && previous.0 == state.staged().0
                    && let Some(child) = previous.1
                    && e.tree().parent(child) == Some(id)
                    && let Some(ix) = folder.entries(e).iter().position(|&entry| entry == child)
                {
                    folder.focus(ix, e);
                }
                folder
            });
        if !same {
            self.scroll = UniformListScrollHandle::new();
            self.grid = None;
            self.drawn = 0..0;
            self.ring = false;
        }
        if !same
            || state.folder_layout() != FolderLayout::Gallery
            || self
                .folder
                .as_ref()
                .zip(state.explorer())
                .is_some_and(|(f, e)| f.entries(e).is_empty())
        {
            for load in self.loading.values() {
                load.stop.store(true, Ordering::Relaxed);
            }
        }
        self.reveal = true;
        cx.notify();
    }

    fn is_showing(&self, state: &AppState) -> bool {
        self.folder
            .as_ref()
            .map_or_else(|| state.shows_gallery(), |folder| folder.is_current(state))
    }

    // Keys, from the stage

    /// Moves tile focus by `motion`, keeps the tile on screen and shows
    /// the ring.
    pub(crate) fn move_focus(&mut self, motion: TileMotion, cx: &mut Context<Self>) {
        if !self.is_showing(self.state.read(cx)) {
            return;
        }
        let grid = self.grid;
        let columns = grid.map_or(1, |grid| grid.columns);
        let motion = match (motion, grid) {
            (TileMotion::PageUp(_), Some(grid)) => TileMotion::PageUp(grid.page()),
            (TileMotion::PageDown(_), Some(grid)) => TileMotion::PageDown(grid.page()),
            (motion, _) => motion,
        };
        if let Some(folder) = &mut self.folder {
            if let Some(e) = self.state.read(cx).explorer() {
                let len = folder.entries(e).len();
                let to = match folder.focused() {
                    Some(from) => tile_after(motion, from, len, columns),
                    None if motion == TileMotion::Last => len.saturating_sub(1),
                    None => 0,
                };
                folder.focus(to, e);
            }
        } else {
            self.state
                .update(cx, |state, cx| state.move_tile(motion, columns, cx));
        }
        self.key_pressed(cx);
    }

    /// A key reached the gallery: the ring shows, on a tile kept on screen.
    pub(crate) fn key_pressed(&mut self, cx: &mut Context<Self>) {
        self.reveal = true;
        self.ring = true;
        cx.notify();
    }

    /// A pointer press anywhere in the gallery hides the ring.
    fn pointer_down(&mut self, cx: &mut Context<Self>) {
        if self.ring {
            self.ring = false;
            cx.notify();
        }
    }

    pub(super) fn open_focused(&mut self, cx: &mut Context<Self>) {
        let state = self.state.read(cx);
        if !self.is_showing(state) {
            return;
        }
        if let Some(folder) = &self.folder {
            let id = state
                .explorer()
                .and_then(|e| folder.entries(e).get(folder.focused().unwrap_or(0)))
                .copied();
            if let Some(id) = id {
                let generation = state.staged().0;
                self.state
                    .update(cx, |state, cx| state.navigate(generation, id, cx));
            }
        } else {
            self.state.update(cx, AppState::open_focus_tile);
        }
    }

    fn open(
        &mut self,
        entry: Entry,
        event: &gpui_kit::ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match entry {
            Entry::Checked(tile) => {
                let opened = self.state.update(cx, |state, cx| {
                    state.shows_gallery() && state.open_tile(tile, cx)
                });
                if !opened {
                    return;
                }
            }
            Entry::Child {
                index,
                id,
                parent,
                generation,
            } => {
                let state = self.state.read(cx);
                let Some(folder) = self.folder.as_mut().filter(|f| f.is_current(state)) else {
                    return;
                };
                let Some(e) = state.explorer() else {
                    return;
                };
                if folder.id != parent
                    || state.staged().0 != generation
                    || folder.entries(e).get(index) != Some(&id)
                {
                    return;
                }
                folder.focus(index, e);
                if event.is_keyboard() || event.click_count() == 2 {
                    self.state
                        .update(cx, |state, cx| state.navigate(generation, id, cx));
                }
                cx.notify();
            }
        }
        window.focus(&self.focus, cx);
    }

    // Layout and drawing

    /// The grid as this frame lays it out: kept for the keys, the scroll
    /// held on what was on screen when the tiles' size or the columns
    /// changed, and the focused tile scrolled into view when asked.
    fn laid_out(&mut self, grid: Grid, cx: &mut Context<Self>) {
        let focused = {
            let state = self.state.read(cx);
            match &self.folder {
                Some(folder) => folder.focused(),
                None => state
                    .explorer()
                    .zip(state.tile())
                    .and_then(|(e, tile)| e.gallery_position(tile)),
            }
        };
        if let Some(was) = self.grid
            && (was.row_height != grid.row_height || was.columns != grid.columns)
        {
            self.reanchor(was, grid, focused);
        }
        self.grid = Some(grid);
        if self.reveal {
            self.reveal = false;
            if let Some(index) = focused {
                self.scroll
                    .scroll_to_item(grid.row_of(index), ScrollStrategy::Nearest);
            }
        }
    }

    /// After a resize changed the tiles' size or the columns: the list
    /// keeps its scroll in pixels, which would now show other rows. The
    /// focused tile, if it was on screen, goes back to where it stood;
    /// otherwise the first tile on screen keeps its place, the same share
    /// of its row above the top.
    fn reanchor(&self, was: Grid, now: Grid, focused: Option<usize>) {
        let handle = &self.scroll.0.borrow().base_handle;
        let offset = handle.offset();
        let scrolled = (-offset.y).max(px(0.));
        let row_top = |grid: Grid, index: usize| grid.row_height * count(grid.row_of(index));
        let on_screen = |index: usize| {
            let top = row_top(was, index) - scrolled;
            top + was.row_height > px(0.) && top < was.viewport
        };
        let scrolled = if let Some(index) = focused.filter(|&index| on_screen(index)) {
            row_top(now, index) - (row_top(was, index) - scrolled)
        } else {
            let first = whole_rows(scrolled / was.row_height);
            let into = (scrolled - was.row_height * count(first)) / was.row_height;
            row_top(now, first * was.columns) + now.row_height * into
        };
        handle.set_offset(point(offset.x, -scrolled.max(px(0.))));
    }

    /// The rows of tiles in `range`.
    fn render_rows(
        &mut self,
        range: Range<usize>,
        grid: Grid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        // The list measures its first row, then builds the rows on screen:
        // the last range asked for is what the frame shows.
        self.drawn = range.clone();
        if !self.is_showing(self.state.read(cx)) {
            return Vec::new();
        }
        if self.folder.is_none() || self.state.read(cx).folder_layout() == FolderLayout::Gallery {
            self.queue_pump(window, cx);
        }
        if self.folder.is_some() && self.state.read(cx).folder_layout() == FolderLayout::List {
            return self.render_list_rows(range, grid, window, cx);
        }
        self.render_tile_rows(range, grid, window, cx)
    }

    fn render_list_rows(
        &self,
        range: Range<usize>,
        grid: Grid,
        window: &Window,
        cx: &Context<Self>,
    ) -> Vec<AnyElement> {
        let state_entity = self.state.clone();
        let state = self.state.read(cx);
        let (Some(explorer), Some(folder)) = (state.explorer(), self.folder.as_ref()) else {
            return Vec::new();
        };
        let generation = state.staged().0;
        let focus = folder
            .focused()
            .and_then(|ix| folder.entries(explorer).get(ix))
            .copied();
        let columns = Columns::for_width(grid.tile.width, window.rem_size());
        Items::new(explorer, Some(folder))
            .from(range.start * grid.columns)
            .take(range.len())
            .enumerate()
            .map(|(offset, id)| {
                let entry = Entry::Child {
                    index: range.start + offset,
                    parent: folder.id,
                    id,
                    generation,
                };
                folder::details_row(
                    explorer,
                    &state_entity,
                    folder::DetailsRow {
                        id,
                        generation,
                        columns,
                        focused: Some(id) == focus,
                    },
                    cx.listener(move |this, event, window, cx| {
                        this.open(entry, event, window, cx);
                    }),
                    cx,
                )
                .into_any_element()
            })
            .collect()
    }

    fn build_tile(
        &mut self,
        id: NodeId,
        at: (usize, usize),
        grid: Grid,
        ring: bool,
        focus: Option<NodeId>,
        cx: &Context<Self>,
    ) -> Option<Tile> {
        let state_entity = self.state.clone();
        let state = self.state.read(cx);
        let explorer = state.explorer()?;
        let tree = explorer.tree();
        let generation = state.staged().0;
        let folder = self.folder.as_ref();
        let kind = folder.map(|_| tree.kind(id));
        let path: Arc<Path> = tree.abs_path(id).into();
        let look = if path.is_absolute() && kind.is_none_or(|k| k == Kind::File) {
            self.thumbs.get(&path)
        } else {
            Some(thumbs::Look::Icon)
        };
        let folder_count = (kind == Some(Kind::Dir)
            && (!tree.is_partial(id) || !tree.children(id).is_empty()))
        .then(|| tree.children(id).len());
        let reveal_check =
            self.hovered == Some(id) || (folder.is_some() && state.selected_count() > 0);
        let entry = match folder {
            Some(f) => Entry::Child {
                index: at.0 * grid.columns + at.1,
                parent: f.id,
                id,
                generation,
            },
            None => Entry::Checked(state.drawn_tile(id)),
        };
        let menu_state = state_entity.clone();
        let check_state = state_entity;
        let is_audio = path.is_absolute()
            && kind.is_none_or(|k| k == Kind::File)
            && matches!(look, Some(thumbs::Look::Audio { .. }));
        let is_video = matches!(look, Some(thumbs::Look::Video { .. }));
        let playing_this = is_audio && self.audio_engine.is_playing_path(&path);
        let tile = Tile::new(
            id,
            tree.name(id),
            tree.extension(id),
            grid.tile,
            cx.listener(move |this, event, window, cx| {
                this.open(entry, event, window, cx);
            }),
        )
        .folder_entry(kind)
        .folder_count(folder_count)
        .look(look)
        .crop(state.tile_crop())
        .selection(
            explorer.check(id),
            explorer.can_check(id),
            reveal_check,
            move |_, cx| {
                check_state.update(cx, |s, cx| s.toggle_tile_check(generation, id, cx));
            },
        )
        .on_hover(cx.listener(move |this, entered: &bool, _, cx| {
            this.hover(id, *entered, cx);
        }))
        .current(state.current() == Some(id) || (folder.is_some() && focus == Some(id)))
        .focus(match (focus == Some(id), ring) {
            (false, _) => Focus::Elsewhere,
            (true, false) => Focus::Here,
            (true, true) => Focus::Ringed,
        })
        .at(at.0, at.1)
        .drag(
            (explorer.tree().is_joined() || explorer.tree().root_path().is_absolute()).then(|| {
                crate::drag::DraggedItems::for_node(self.state.clone(), generation, id, false)
            }),
        )
        .context_menu(move |menu, _, cx| {
            crate::context_menu::build_node_menu(menu, &menu_state, generation, id, None, cx)
        });
        let tile = if is_audio {
            let aud_path = Arc::clone(&path);
            let gallery_weak = cx.weak_entity();
            tile.audition(playing_this, move |_, cx| {
                drop(gallery_weak.update(cx, |this, cx| {
                    this.toggle_inline_audition(Arc::clone(&aud_path), cx);
                }));
            })
        } else {
            tile
        };
        let tile = if is_video {
            let scrub_idx = self.scrub.and_then(|(n, ix)| (n == id).then_some(ix));
            let gallery_weak = cx.weak_entity();
            tile.scrub(scrub_idx, move |frame_idx, _, cx| {
                drop(gallery_weak.update(cx, |this, cx| {
                    this.scrub_video(id, frame_idx, cx);
                }));
            })
        } else {
            tile
        };
        Some(tile)
    }

    pub(crate) fn stop_audition(&mut self) {
        self.audition_task = None;
        if let Some(path) = self.audition_path.take()
            && self.audio_engine.is_playing_path(&path)
        {
            self.audio_engine.stop();
        }
    }

    fn toggle_inline_audition(&mut self, path: Arc<Path>, cx: &mut Context<Self>) {
        if self.audio_engine.is_playing_path(&path) {
            self.audio_engine.stop();
            self.audition_task = None;
            self.audition_path = None;
            cx.notify();
            return;
        }
        if let Some(prev) = self.audition_path.take()
            && self.audio_engine.is_playing_path(&prev)
        {
            self.audio_engine.stop();
        }
        let engine = self.audio_engine.clone();
        self.audition_path = Some(Arc::clone(&path));
        self.audition_task = Some(cx.spawn(async move |this, cx| {
            let decode_path = Arc::clone(&path);
            let decoded = cx
                .background_spawn(async move { crate::audio::decode_audio(&decode_path, 1) })
                .await;
            let Ok(decoded) = decoded else {
                return;
            };
            engine.load(Arc::clone(&path), &decoded, 0, true);
            drop(this.update(cx, |_, cx| cx.notify()));
            // Refresh the tile button once playback completes.
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(80))
                    .await;
                if !engine.is_playing_path(&path) {
                    drop(this.update(cx, |g, cx| {
                        g.audition_task = None;
                        if g.audition_path.as_deref() == Some(path.as_ref()) {
                            g.audition_path = None;
                        }
                        cx.notify();
                    }));
                    break;
                }
            }
        }));
    }

    fn render_tile_rows(
        &mut self,
        range: Range<usize>,
        grid: Grid,
        window: &Window,
        cx: &Context<Self>,
    ) -> Vec<AnyElement> {
        let focus: Option<NodeId> = {
            let state = self.state.read(cx);
            let Some(explorer) = state.explorer() else {
                return Vec::new();
            };
            match self.folder.as_ref() {
                Some(f) => f
                    .focused()
                    .and_then(|ix| f.entries(explorer).get(ix))
                    .copied(),
                None => state.tile(),
            }
        };
        let ring = self.ring && self.focus.is_focused(window);
        if self.grouping == ResultGrouping::Stacks {
            let (ids, entries) = self.compute_stacks(cx);
            return range
                .map(|row| {
                    let start = row * grid.columns;
                    let end = (start + grid.columns).min(entries.len());
                    let tiles: Vec<Tile> = (start..end)
                        .enumerate()
                        .filter_map(|(column, slot)| {
                            let entry = entries[slot];
                            let id = *ids.get(entry.item_index)?;
                            let mut tile =
                                self.build_tile(id, (row, column), grid, ring, focus, cx)?;
                            if entry.is_member {
                                tile = tile.stack_member(true);
                            } else if let Some(stack_id) =
                                entry.stack_id.filter(|_| entry.stack_size > 1)
                            {
                                let weak = cx.weak_entity();
                                tile = tile.stack_badge(
                                    stack_id,
                                    entry.stack_size,
                                    entry.expanded,
                                    move |_, cx| {
                                        let _alive = weak.update(cx, |this, cx| {
                                            this.toggle_stack_expanded(stack_id, cx);
                                        });
                                    },
                                );
                            }
                            Some(tile)
                        })
                        .collect();
                    div()
                        .id(("tile-row", row))
                        .role(Role::Row)
                        .h(grid.row_height)
                        .w_full()
                        .pt(GAP)
                        .px(GAP)
                        .flex()
                        .gap(GAP)
                        .children(tiles)
                        .into_any_element()
                })
                .collect();
        }
        let ids: Vec<NodeId> = {
            let state = self.state.read(cx);
            let Some(explorer) = state.explorer() else {
                return Vec::new();
            };
            Items::new(explorer, self.folder.as_ref())
                .from(range.start * grid.columns)
                .take(range.len() * grid.columns)
                .collect()
        };
        let mut files = ids.into_iter();
        range
            .map(|row| {
                let tiles: Vec<Tile> = (0..grid.columns)
                    .map_while(|column| Some((column, files.next()?)))
                    .filter_map(|(column, id)| {
                        self.build_tile(id, (row, column), grid, ring, focus, cx)
                    })
                    .collect();
                div()
                    .id(("tile-row", row))
                    .role(Role::Row)
                    .h(grid.row_height)
                    .w_full()
                    .pt(GAP)
                    .px(GAP)
                    .flex()
                    .gap(GAP)
                    .children(tiles)
                    .into_any_element()
            })
            .collect()
    }

    fn render_topics_body(
        &mut self,
        tile_size: f32,
        scale: f32,
        size: gpui_kit::Size<gpui_kit::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (ids, sections) = self.compute_topics(cx);
        let grid = Grid::with_minimum(size, ids.len().max(1), scale, px(tile_size));
        self.grid = Some(grid);
        self.queue_pump(window, cx);
        let focus = {
            let state = self.state.read(cx);
            state
                .explorer()
                .and_then(|explorer| match self.folder.as_ref() {
                    Some(f) => f
                        .focused()
                        .and_then(|ix| f.entries(explorer).get(ix))
                        .copied(),
                    None => state.tile(),
                })
        };
        let ring = self.ring && self.focus.is_focused(window);
        let mut body = v_flex().size_full().overflow_y_scrollbar().pb(GAP);

        for section in sections {
            let collapsed = self.collapsed_topics.contains(&section.id);
            let header = render_gallery_topic_header(
                section.id,
                section.label,
                section.indices.len(),
                section.is_other,
                collapsed,
                cx,
            );
            body = body.child(header);
            if collapsed {
                continue;
            }
            let tiles: Vec<Tile> = section
                .indices
                .iter()
                .enumerate()
                .filter_map(|(pos, &idx)| {
                    let id = *ids.get(idx)?;
                    self.build_tile(id, (section.id, pos), grid, ring, focus, cx)
                })
                .collect();
            body = body.child(
                h_flex()
                    .w_full()
                    .flex_wrap()
                    .p(GAP)
                    .gap(GAP)
                    .children(tiles),
            );
        }
        div()
            .id("gallery-topics-body")
            .test_support()
            .size_full()
            .child(body)
            .into_any_element()
    }

    // Reading tiles

    /// Looks at what to read once the frame being drawn is done.
    fn queue_pump(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !self.pump_queued {
            self.pump_queued = true;
            cx.defer_in(window, |this, window, cx| {
                this.pump_queued = false;
                this.pump(window, cx);
            });
        }
    }

    /// Tells the reads for tiles off screen to stop, and starts reading
    /// the tiles on screen and either side, nearest first, while fewer than
    /// [`LOADS`] reads are under way.
    fn pump(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let wanted = self.wanted(cx);
        let keep: HashSet<&Path> = wanted.iter().map(|want| want.path.as_ref()).collect();
        for (path, load) in &self.loading {
            if !keep.contains(path.as_ref()) {
                load.stop.store(true, Ordering::Relaxed);
            }
        }
        for want in wanted {
            if self.loading.len() >= LOADS {
                break;
            }
            if !self.loading.contains_key(&want.path) {
                self.start(want, window, cx);
            }
        }
    }

    /// The tiles to read, nearest the viewport first: those drawn, then
    /// the row below, then the row above.
    fn wanted(&self, cx: &App) -> Vec<Want> {
        let state = self.state.read(cx);
        let (Some(grid), Some(explorer)) = (self.grid, state.explorer()) else {
            return Vec::new();
        };
        if !self.is_showing(state)
            || self.folder.is_some() && state.folder_layout() != FolderLayout::Gallery
        {
            return Vec::new();
        }
        let items = Items::new(explorer, self.folder.as_ref());
        let tree = explorer.tree();
        let generation = state.gallery_version().0;
        let fit = grid.thumbnail_box();
        let drawn = self.drawn.start.min(grid.rows)..self.drawn.end.min(grid.rows);
        let below = drawn.end..(drawn.end + 1).min(grid.rows);
        let above = drawn.start.saturating_sub(1)..drawn.start;
        let mut wanted = Vec::new();
        for rows in [drawn, below, above] {
            let count = rows.len() * grid.columns;
            for id in items.from(rows.start * grid.columns).take(count) {
                if self.folder.is_some() && tree.kind(id) != Kind::File {
                    continue;
                }
                let path: Arc<Path> = tree.abs_path(id).into();
                if !path.is_absolute() {
                    continue;
                }
                if let Some(Reading { held }) = self.thumbs.wants(&path, generation, fit) {
                    wanted.push(Want {
                        path,
                        name: tree.name(id).to_owned().into(),
                        held,
                        fit,
                        tree: generation,
                    });
                }
            }
        }
        wanted
    }

    /// Reads one tile on the background executor.
    fn start(&mut self, want: Want, window: &mut Window, cx: &mut Context<Self>) {
        let svg = self.svg.clone();
        let disk_cache = self.disk_cache.clone();
        let Want {
            path,
            name,
            held,
            fit,
            tree,
        } = want;
        let (key, read_path) = (Arc::clone(&path), Arc::clone(&path));
        let stop = Arc::new(AtomicBool::new(false));
        let read_stop = Arc::clone(&stop);
        let task = cx.spawn_in(window, async move |this, cx| {
            let read = cx
                .background_spawn(async move {
                    read::read(
                        &read_path,
                        &name,
                        held,
                        fit,
                        &svg,
                        disk_cache.as_deref(),
                        &read_stop,
                    )
                })
                .await;
            this.update_in(cx, |this, window, cx| {
                this.landed(path, read, fit, tree, window, cx);
            })
        });
        self.loading.insert(key, Load { _task: task, stop });
    }

    /// A tile's read has ended: its slot frees; keep what it read, release
    /// what that pushed out, and redraw, which starts the next reads.
    fn landed(
        &mut self,
        path: Arc<Path>,
        read: Read,
        fit: (u32, u32),
        tree: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.loading.remove(&path);
        for image in self.thumbs.insert(path, read, fit, tree) {
            cx.drop_image(image, Some(window));
        }
        cx.notify();
    }
}

#[derive(Clone, Copy)]
enum Entry {
    Checked(crate::state::DrawnTile),
    Child {
        index: usize,
        parent: NodeId,
        id: NodeId,
        generation: u64,
    },
}

/// Random access into either source, without materializing the checked set
/// or walking offscreen siblings to find the first row of the viewport.
enum Items<'a> {
    Checked(&'a Explorer),
    Children(&'a [NodeId]),
}

impl<'a> Items<'a> {
    fn new(e: &'a Explorer, folder: Option<&'a Folder>) -> Self {
        folder.map_or(Self::Checked(e), |f| Self::Children(f.entries(e)))
    }
    fn len(&self) -> usize {
        match self {
            Self::Checked(e) => e.gallery_len(),
            Self::Children(ids) => ids.len(),
        }
    }
    fn from(&self, start: usize) -> Box<dyn Iterator<Item = NodeId> + '_> {
        match self {
            Self::Checked(e) => Box::new(e.gallery_from(start)),
            Self::Children(ids) => Box::new(ids.get(start..).unwrap_or_default().iter().copied()),
        }
    }
}

/// A count of rows or tiles as a multiplier of pixels.
#[expect(
    clippy::cast_precision_loss,
    reason = "a row count past 2^24 only blurs a fraction of a row"
)]
fn count(n: usize) -> f32 {
    n as f32
}

/// The whole rows in a number of rows.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the value is floored and clamped to zero; rows number far below usize::MAX"
)]
fn whole_rows(rows: f32) -> usize {
    rows.floor().max(0.) as usize
}

/// A tile to read.
struct Want {
    path: Arc<Path>,
    name: SharedString,
    /// Unless it is as this.
    held: Option<Stamp>,
    fit: (u32, u32),
    tree: u64,
}

struct RenderState {
    tile_size: f32,
    tile_crop: TileCrop,
    sort: Sort,
    tiles: usize,
    folder_bar: Option<folder::FolderToolbar>,
    list: bool,
    header: Option<AnyElement>,
    empty: Option<&'static str>,
    is_folder: bool,
}

impl Gallery {
    fn snapshot_render(&self, cx: &App) -> RenderState {
        let state = self.state.read(cx);
        let tile_size = state.tile_size();
        let tile_crop = state.tile_crop();
        let sort = state.sort();
        let folder_layout = state.folder_layout();
        let folder = self
            .folder
            .as_ref()
            .filter(|f| f.is_current(state))
            .zip(state.explorer());
        let tiles = state
            .explorer()
            .map_or(0, |e| Items::new(e, folder.map(|(f, _)| f)).len());
        let options = folder.map(|(f, e)| folder::Options::new(e, f.id));
        let folder_bar = folder.map(|(f, e)| folder::FolderToolbar {
            layout: folder_layout,
            total: e.children(f.id).len(),
            filtered: e.is_filter_active(),
        });
        let list = folder.is_some() && folder_layout == FolderLayout::List;
        let header = options.filter(|_| list).map(|o| {
            columns::column_header("folder-header", o.sort, self.state.clone()).into_any_element()
        });
        let empty = folder.filter(|_| tiles == 0).map(|(f, e)| f.empty_label(e));
        RenderState {
            tile_size,
            tile_crop,
            sort,
            tiles,
            folder_bar,
            list,
            header,
            empty,
            is_folder: folder.is_some(),
        }
    }

    fn render_toolbar(&self, snap: &RenderState, cx: &Context<Self>) -> impl IntoElement + use<> {
        let grouping = self.search_store.is_some().then(|| {
            let entity = cx.weak_entity();
            folder::GroupingControl {
                active: self.grouping,
                on_select: Rc::new(move |mode, cx| {
                    let _alive = entity.update(cx, |this, cx| this.set_grouping(mode, cx));
                }),
            }
        });
        folder::toolbar(
            folder::Toolbar {
                sort: snap.sort,
                crop: snap.tile_crop,
                count: snap.tiles,
                count_override: None,
                folder: snap.folder_bar,
                density: Some(self.density.clone()),
                grouping,
                state: self.state.clone(),
            },
            cx,
        )
    }
}

impl Render for Gallery {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.renders += 1;
        let snap = self.snapshot_render(cx);
        if (self.density.read(cx).value().end() - snap.tile_size).abs() >= 0.5 {
            self.density.update(cx, |slider, cx| {
                slider.set_value(snap.tile_size, window, cx);
            });
        }
        let toolbar = self.render_toolbar(&snap, cx);
        let surface = if snap.list {
            "folder-list"
        } else if snap.is_folder {
            "folder-gallery"
        } else {
            "gallery"
        };
        let row_height = window.rem_size() * 2.;
        let scale = window.scale_factor();
        let active_grouping = if snap.list {
            ResultGrouping::None
        } else {
            self.grouping
        };
        if active_grouping != ResultGrouping::None {
            self.ensure_centroids_loaded(cx);
        }
        let tiles = if active_grouping == ResultGrouping::Stacks {
            self.compute_stacks(cx).1.len()
        } else {
            snap.tiles
        };
        let rows = cx.processor(|this, (range, grid): (Range<usize>, Grid), window, cx| {
            this.render_rows(range, grid, window, cx)
        });
        let laid_out = cx.processor(|this, grid: Grid, _, cx| this.laid_out(grid, cx));
        let scroll = self.scroll.clone();
        let (list, tile_size) = (snap.list, snap.tile_size);
        let entity = cx.entity();

        let body = div()
            .id(surface)
            .test_support()
            .role(if list { Role::List } else { Role::Grid })
            .aria_label(if list { "Folder contents" } else { "Gallery" })
            .when_some(
                self.grid
                    .filter(|_| !list && active_grouping != ResultGrouping::Topics),
                |grid, laid_out| {
                    grid.aria_row_count(laid_out.rows)
                        .aria_column_count(laid_out.columns)
                },
            )
            .relative()
            .size_full()
            .capture_any_mouse_down(cx.listener(|this, _, _, cx| this.pointer_down(cx)))
            .child(container_query(move |size, window, cx| {
                if active_grouping == ResultGrouping::Topics {
                    return entity.update(cx, |this, cx| {
                        this.render_topics_body(tile_size, scale, size, window, cx)
                    });
                }
                let grid = if list {
                    Grid::list(size, tiles, row_height)
                } else {
                    Grid::with_minimum(size, tiles, scale, px(tile_size))
                };
                laid_out(grid, window, cx);
                uniform_list("tiles", grid.rows, move |range, window, cx| {
                    rows((range, grid), window, cx)
                })
                .track_scroll(&scroll)
                .size_full()
                .pb(GAP)
                .into_any_element()
            }))
            .when(active_grouping != ResultGrouping::Topics, |el| {
                el.vertical_scrollbar(&self.scroll)
            });
        v_flex()
            .size_full()
            .child(toolbar)
            .children(snap.header)
            .child(div().flex_1().min_h_0().relative().child(body).when_some(
                snap.empty,
                |view, label| {
                    view.child(
                        div()
                            .id("folder-empty")
                            .test_support()
                            .absolute()
                            .inset_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(label),
                    )
                },
            ))
    }
}

fn render_gallery_topic_header(
    section_id: usize,
    label: String,
    count: usize,
    is_other: bool,
    collapsed: bool,
    cx: &Context<Gallery>,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let count_text: SharedString = format!("{count}").into();
    h_flex()
        .id(("gallery-topic-header", section_id))
        .test_support()
        .role(Role::Button)
        .aria_label(label.clone())
        .w_full()
        .px_3()
        .py_2()
        .gap_2()
        .items_center()
        .border_b_1()
        .border_color(theme.border.opacity(0.6))
        .cursor_pointer()
        .hover(move |s| s.bg(theme.muted.opacity(0.5)))
        .on_click(cx.listener(move |this, _, _, cx| {
            this.toggle_topic_collapsed(section_id, cx);
        }))
        .child(
            Icon::new(if collapsed {
                Icons::ChevronRight
            } else {
                Icons::ChevronDown
            })
            .size_3p5()
            .text_color(theme.muted_foreground),
        )
        .child(
            div()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(if is_other {
                    theme.muted_foreground
                } else {
                    theme.foreground
                })
                .child(label),
        )
        .child(
            div()
                .px_1p5()
                .py_0p5()
                .rounded_full()
                .bg(if is_other {
                    theme.muted
                } else {
                    theme.primary.opacity(0.14)
                })
                .font_features(TABULAR_FIGURES.clone())
                .text_size(px(10.))
                .text_color(if is_other {
                    theme.muted_foreground
                } else {
                    theme.primary
                })
                .child(count_text),
        )
}

#[cfg(test)]
mod tests {
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AppContext as _, TestAppContext, px, size};

    use crate::stage::grouping::ResultGrouping;
    use crate::{AppView, FolderLayout, Launch, Session};

    fn seed_grouped_gallery_dir() -> (tempfile::TempDir, tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let store = tempfile::tempdir().unwrap();

        let burst_1 = root.join("sunset_burst_1.jpg");
        let burst_2 = root.join("sunset_burst_2.jpg");
        let burst_3 = root.join("sunset_burst_3.jpg");
        let note_1 = root.join("studio_notes.txt");
        let note_2 = root.join("studio_mix.txt");
        for img_path in [&burst_1, &burst_2, &burst_3] {
            image::RgbImage::from_pixel(16, 16, image::Rgb([220, 120, 40]))
                .save(img_path)
                .unwrap();
        }
        std::fs::write(&note_1, "studio notes\n").unwrap();
        std::fs::write(&note_2, "studio mix\n").unwrap();

        let vec_in_plane = |cos: f32, axis: usize| -> Vec<f32> {
            let mut v = vec![0.0_f32; crate::search::backend::WIDTH];
            v[0] = cos;
            v[axis] = (1.0 - cos * cos).max(0.0).sqrt();
            v
        };
        let pair_vec = |a: usize, b: usize, cos: f32| -> Vec<f32> {
            let mut v = vec![0.0_f32; crate::search::backend::WIDTH];
            v[a] = cos;
            v[b] = (1.0 - cos * cos).max(0.0).sqrt();
            v
        };
        crate::search::seed_vectors_for_test(
            store.path(),
            &root,
            &[
                (&burst_1, vec_in_plane(1.0, 1), Vec::new()),
                (&burst_2, vec_in_plane(0.98, 1), Vec::new()),
                (&burst_3, vec_in_plane(0.97, 2), Vec::new()),
                (&note_1, pair_vec(4, 5, 1.0), Vec::new()),
                (&note_2, pair_vec(4, 5, 0.85), Vec::new()),
            ],
        )
        .unwrap();
        (dir, store, root)
    }

    #[gpui_kit::test]
    fn folder_gallery_similarity_stacks_and_topic_grouping(cx: &mut TestAppContext) {
        let (_dir, store, root) = seed_grouped_gallery_dir();

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
        });
        let session = Session {
            search_dir: Some(store.path().to_owned()),
            folder_layout: FolderLayout::Gallery,
            ..Session::default()
        };
        let window_handle = cx.add_window(|window, cx| {
            window.resize(size(px(1100.), px(720.)));
            AppView::with_session(Launch::Folders(vec![root]), session, window, cx)
        });
        cx.run_until_parked();
        let view = window_handle.root(cx).unwrap();
        let handle = *window_handle;

        let root_row = cx.read_entity(&view, |v, cx| {
            v.state().read(cx).explorer().unwrap().rows()[0].index()
        });
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.click(("row", root_row), cx);
        })
        .unwrap();
        cx.run_until_parked();

        let gallery = cx.read_entity(&view, |v, cx| v.stage().read(cx).gallery().clone());
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.find("gallery-grouping").visible());
            gallery.update(cx, |g, cx| g.set_grouping(ResultGrouping::Stacks, cx));
        })
        .unwrap();
        cx.run_until_parked();

        let (stack_count, stack_id) = cx.read_entity(&gallery, |g, cx| {
            let entries = g.compute_stacks(cx).1;
            let sid = entries.iter().find_map(|e| e.stack_id);
            (entries.len(), sid)
        });
        assert_eq!(
            stack_count, 3,
            "5 folder files collapse to 1 burst + 2 notes"
        );
        let stack_id = stack_id.expect("burst stack exists");

        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.find(("gallery-stack-badge", stack_id)).visible());
            w.click(("gallery-stack-badge", stack_id), cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            cx.read_entity(&gallery, |g, cx| g.compute_stacks(cx).1.len()),
            5,
            "clicking ×3 expands burst stack inline"
        );

        cx.update_window(handle, |_, _, cx| {
            gallery.update(cx, |g, cx| g.set_grouping(ResultGrouping::Topics, cx));
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.find("gallery-topics-body").visible());
            assert!(w.find(("gallery-topic-header", 0usize)).visible());
            w.click(("gallery-topic-header", 0usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert!(cx.read_entity(&gallery, |g, _| g.collapsed_topics.contains(&0)));
    }
}

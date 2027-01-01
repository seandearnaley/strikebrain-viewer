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
    Arrangement, GroupLayout, GroupRow, Groups, ResultGrouping, RowMetrics, Slot, SlotRole,
    topic_header,
};
use crate::audio::Audition;
use crate::columns::{self, Columns};
use crate::context_menu::{IndexMenuActions, build_node_menu};
use crate::search::graph::load_scope_centroids;
use crate::search::slab::CentroidItem;
use crate::state::{FolderLayout, StageView, TILE_SIZE_MAX, TILE_SIZE_MIN, TileCrop, tile_after};
use explorer::{Explorer, HeldNode, Kind, NodeId, Sort};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::slider::{SliderEvent, SliderState};
use gpui_kit::component::{ActiveTheme as _, v_flex, v_virtual_list};
use gpui_kit::{
    AnyElement, App, AppContext as _, ClickEvent, Context, Entity, FocusHandle, IntoElement,
    ParentElement as _, Pixels, Render, RenderImage, Role, ScrollStrategy, SharedString, Size,
    StatefulInteractiveElement as _, Styled as _, Subscription, SvgRenderer, Task,
    TestSupportExt as _, UniformListScrollHandle, Window, container_query, div, point, prelude::*,
    px, uniform_list,
};

use crate::state::{AppState, StateEvent, TileMotion};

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

const UNREADABLE: &str = "Couldn't read search index";

const NOT_INDEXED: &str = "No indexed files in this folder";
const NOT_INDEXED_FILES: &str = "No indexed files";

/// What the gallery draws from the state: it redraws when this changes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Seen {
    shows: bool,
    folder_layout: Option<FolderLayout>,
    version: (u64, u64),
    current: Option<HeldNode>,
    tile: Option<HeldNode>,
    sort: Sort,
    tile_size_px: u16,
    tile_crop: TileCrop,
    following: bool,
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
            following: state.is_following_folder(),
        }
    }
}

/// What a grouping of the items was found from: found again when it changes.
#[derive(Clone, Debug, PartialEq)]
struct GroupedFrom {
    items: (u64, u64),
    folder: Option<(HeldNode, folder::Options)>,
    sort: Sort,
    centroids: u64,
    mode: ResultGrouping,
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

#[derive(Clone, Copy, Debug)]
enum Drew {
    Grid,
    Groups { focused_row: Option<usize> },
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
    /// The tree of that layout, and the place of the focused tile in it.
    laid_out_in: Option<(u64, Option<usize>)>,
    drew: Drew,
    /// The first tile last drawn: its place and its file.
    first_drawn: Option<(usize, PathBuf)>,
    /// Scroll the focused tile into view at the next layout.
    reveal: bool,
    /// The focus ring shows: after a key press, until a pointer press.
    ring: bool,
    /// Which tile's element the pointer is over, by [`HeldNode::index`].
    hovered_tile: Option<usize>,
    /// Active hover-scrubbing `(hovered_tile, frame_index)` for video contact strips.
    scrub: Option<(usize, usize)>,
    hover_strip: Option<(Arc<Path>, Vec<Arc<RenderImage>>)>,
    hover_strip_load: Option<(Arc<Path>, Load)>,
    /// Tile density slider state, synced with `AppState::tile_size`.
    density: Entity<SliderState>,
    /// The rows of tiles the last frame built.
    drawn: Range<usize>,
    thumbs: Thumbs,
    disk_cache: Option<Arc<disk_cache::DiskCache>>,
    audio_engine: crate::audio::AudioEngine,
    audition: Audition,
    /// The reads under way, by file.
    loading: HashMap<Arc<Path>, Load>,
    /// A look at what to read is waiting for the frame to end.
    pump_queued: bool,
    svg: SvgRenderer,
    search_store: Option<PathBuf>,
    search_profile: crate::ModelProfile,
    groups: Groups,
    /// The items the groups were found among, in the ungrouped order.
    grouped_items: Vec<HeldNode>,
    grouped_paths: Vec<PathBuf>,
    grouped_folder: Option<PathBuf>,
    grouped_from: Option<GroupedFrom>,
    group_task: Option<Task<()>>,
    centroids: Arc<HashMap<PathBuf, CentroidItem>>,
    centroid_key: Option<(Vec<PathBuf>, crate::ModelProfile, u64)>,
    centroid_index_rev: u64,
    centroid_gen: u64,
    centroid_task: Option<Task<()>>,
    /// How many times the vectors have loaded.
    centroid_loads: u64,
    unreadable_roots: Vec<PathBuf>,
    ungrouped_for: Option<&'static str>,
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
                    // Focus that moved, by whatever means, is kept on screen;
                    // a rescan gives the same file another node. A folder has
                    // a focus of its own.
                    if seen.tile != this.seen.tile && seen.folder_layout.is_none() {
                        let rescanned = seen.version.0 != this.seen.version.0;
                        this.reveal |= !rescanned || this.focus_was_on_screen();
                    }
                    if !seen.shows && seen.folder_layout != Some(FolderLayout::Gallery) {
                        // Thumbnails are hidden: their reads stop.
                        for load in this.loading.values() {
                            load.stop.store(true, Ordering::Relaxed);
                        }
                        this.stop_audition();
                        this.clear_hover_strip(None, cx);
                    }
                    this.seen = seen;
                    this.stop_a_sound_left_behind(cx);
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
            this.stop_audition();
            this.hover_strip_load = None;
            if let Some((_, frames)) = this.hover_strip.take() {
                for image in frames {
                    cx.drop_image(image, None);
                }
            }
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
            laid_out_in: None,
            drew: Drew::Grid,
            first_drawn: None,
            reveal: true,
            ring: false,
            hovered_tile: None,
            scrub: None,
            hover_strip: None,
            hover_strip_load: None,
            density,
            drawn: 0..0,
            thumbs: Thumbs::with_budget(THUMBNAIL_BYTES),
            disk_cache,
            audition: Audition::new(audio_engine.clone()),
            audio_engine,
            loading: HashMap::new(),
            pump_queued: false,
            svg: cx.svg_renderer(),
            search_store,
            search_profile,
            groups: Groups::default(),
            grouped_items: Vec::new(),
            grouped_paths: Vec::new(),
            grouped_folder: None,
            grouped_from: None,
            group_task: None,
            centroids: Arc::new(HashMap::new()),
            centroid_key: None,
            centroid_index_rev: 0,
            centroid_gen: 0,
            centroid_task: None,
            centroid_loads: 0,
            unreadable_roots: Vec::new(),
            ungrouped_for: None,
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
            crate::explorer_panel::IndexEvent::IndexMoved
            | crate::explorer_panel::IndexEvent::Reconciled(
                crate::search::library::ReconcileDelta::ReloadAll,
            ) => {
                self.invalidate_centroids(cx);
            }
            crate::explorer_panel::IndexEvent::Committed(_)
            | crate::explorer_panel::IndexEvent::Reconciled(
                crate::search::library::ReconcileDelta::Pruned(_),
            )
            | crate::explorer_panel::IndexEvent::StopSearch(_) => {}
        }
    }

    pub(crate) fn set_grouping(&mut self, grouping: ResultGrouping, cx: &mut Context<Self>) {
        if self.groups.set_mode(grouping) {
            self.grouped_from = None;
            self.scroll = UniformListScrollHandle::new();
            self.reveal = true;
            cx.notify();
        }
    }

    fn invalidate_centroids(&mut self, cx: &mut Context<Self>) {
        self.centroid_index_rev = self.centroid_index_rev.wrapping_add(1);
        self.centroid_key = None;
        if self.groups.mode() != ResultGrouping::None {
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
            let (map, unreadable) = cx
                .background_spawn(async move {
                    let mut map = HashMap::new();
                    let mut unreadable = Vec::new();
                    for root in &roots {
                        let roots = std::slice::from_ref(root);
                        match load_scope_centroids(&store, profile, roots, root) {
                            Ok(items) => {
                                map.extend(items.into_iter().map(|item| (item.path.clone(), item)));
                            }
                            Err(_) => unreadable.push(root.clone()),
                        }
                    }
                    (map, unreadable)
                })
                .await;
            let _alive = this.update(cx, |this, cx| {
                if this.centroid_gen != gen_id {
                    return;
                }
                this.centroid_task = None;
                this.centroids = Arc::new(map);
                this.unreadable_roots = unreadable;
                this.centroid_loads += 1;
                cx.notify();
            });
        }));
    }

    /// Finds the groups of the items on screen, off the UI thread, unless
    /// they are known. Until they are, the groups found last stay while they
    /// are of the same tree and folder, and the items show ungrouped if not.
    fn find_groups(&mut self, cx: &mut Context<Self>) {
        let state = self.state.read(cx);
        let Some(explorer) = state.explorer() else {
            return;
        };
        let (tree, checks) = state.gallery_version();
        let folder = self
            .folder
            .as_ref()
            .and_then(|folder| explorer.tree().node(folder.node));
        let from = GroupedFrom {
            // What is checked is not a matter of what a folder holds.
            items: (tree, if self.folder.is_some() { 0 } else { checks }),
            folder: self
                .folder
                .as_ref()
                .zip(folder)
                .map(|(folder, id)| (folder.node, folder::Options::new(explorer, id))),
            sort: state.sort(),
            centroids: self.centroid_loads,
            mode: self.groups.mode(),
        };
        if self.grouped_from.as_ref() == Some(&from) {
            return;
        }
        let folder_path = folder.map(|id| explorer.tree().abs_path(id));
        let same_place = self
            .grouped_from
            .as_ref()
            .is_some_and(|was| was.mode == from.mode && self.grouped_folder == folder_path);
        let tree = Arc::clone(explorer.tree());
        if same_place
            && self.groups.found().is_some()
            && self
                .grouped_from
                .as_ref()
                .is_some_and(|was| was.items.0 != from.items.0)
        {
            for (slot, path) in self.grouped_items.iter_mut().zip(&self.grouped_paths) {
                if let Some(id) = tree.find_abs(path) {
                    *slot = tree.hold(id);
                }
            }
        }
        let Some(source_items) = Items::for_state(state, self.folder.as_ref()) else {
            return;
        };
        let items: Vec<HeldNode> = source_items.from(0).map(|id| tree.hold(id)).collect();
        let (centroids, mode) = (Arc::clone(&self.centroids), from.mode);
        let unreadable = self.unreadable_roots.clone();
        let is_loaded = self.centroid_loads > 0;
        let folder = folder_path.clone();
        self.grouped_from = Some(from.clone());
        if !same_place {
            self.groups.set_found(None);
        }
        self.group_task = Some(cx.spawn(async move |this, cx| {
            let (items, paths, ungrouped_for, found) = cx
                .background_spawn(async move {
                    let path = |id| tree.abs_path(id);
                    let paths: Vec<PathBuf> = items
                        .iter()
                        .map(|&node| tree.node(node).map_or_default(path))
                        .collect();
                    let indexed = paths.iter().any(|path| centroids.contains_key(path));
                    let found = indexed.then(|| Arrangement::find(mode, &paths, &centroids));
                    let is_in = |root: &PathBuf| paths.iter().any(|path| path.starts_with(root));
                    let ungrouped_for = if indexed || paths.is_empty() || !is_loaded {
                        None
                    } else if unreadable.iter().any(is_in) {
                        Some(UNREADABLE)
                    } else {
                        let filtered_out = folder.as_deref().is_some_and(|dir| {
                            centroids.keys().any(|path| path.parent() == Some(dir))
                        });
                        let label = if folder.is_some() {
                            NOT_INDEXED
                        } else {
                            NOT_INDEXED_FILES
                        };
                        (!filtered_out).then_some(label)
                    };
                    (items, paths, ungrouped_for, found.flatten())
                })
                .await;
            let _alive = this.update(cx, |this, cx| {
                if this.grouped_from.as_ref() == Some(&from) {
                    // Where nothing was grouped before, the tile with focus
                    // is looked for; found again, the groups stay put.
                    this.reveal |= this.groups.found().is_none() && found.is_some();
                    this.ungrouped_for = ungrouped_for;
                    this.grouped_items = items;
                    this.grouped_paths = paths;
                    this.grouped_folder = folder_path;
                    this.groups.set_found(found);
                    cx.notify();
                }
            });
        }));
    }

    /// The groups on screen, as they were last laid out.
    fn grouped_layout(&self, state: &AppState) -> Option<&Rc<GroupLayout>> {
        let list = self.folder.is_some() && state.folder_layout() == FolderLayout::List;
        self.groups.layout().filter(|_| !list)
    }

    /// The place, among the items grouped, of the tile with focus. The items
    /// may have changed since: it goes by the file.
    fn focused_item(&self, state: &AppState) -> Option<usize> {
        let node = match &self.folder {
            Some(folder) => {
                let explorer = state.explorer()?;
                let id = folder.entries(explorer).get(folder.focused()?)?;
                explorer.tree().hold(id)
            }
            None => state.tile()?,
        };
        self.grouped_items.iter().position(|&item| item == node)
    }

    /// The tile with focus, by its place in the ungrouped order.
    fn focused_place(&self, state: &AppState) -> Option<usize> {
        if let Some(folder) = &self.folder {
            return folder.focused();
        }
        if let Some(order) = state.gallery_order_live() {
            return state
                .tile()
                .and_then(|tile| order.iter().position(|&h| h == tile));
        }
        state
            .explorer()
            .zip(state.tile())
            .and_then(|(e, tile)| e.gallery_position(e.tree().node(tile)?))
    }

    fn clear_hover_strip(&mut self, mut window: Option<&mut Window>, cx: &mut App) {
        self.hover_strip_load = None;
        if let Some((_, frames)) = self.hover_strip.take() {
            for image in frames {
                cx.drop_image(image, window.as_deref_mut());
            }
        }
    }

    fn load_hover_strip(&mut self, path: Arc<Path>, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .hover_strip
            .as_ref()
            .is_some_and(|(held, _)| *held == path)
            || self
                .hover_strip_load
                .as_ref()
                .is_some_and(|(held, _)| *held == path)
        {
            return;
        }
        self.clear_hover_strip(Some(window), cx);
        let fit = self.grid.map_or((320, 240), |g| g.thumbnail_box());
        let disk_cache = self.disk_cache.clone();
        let read_path = Arc::clone(&path);
        let key = Arc::clone(&path);
        let stop = Arc::new(AtomicBool::new(false));
        let read_stop = Arc::clone(&stop);
        let task = cx.spawn_in(window, async move |this, cx| {
            let strip = cx
                .background_spawn(async move {
                    let stamp = super::load::stamp(&read_path)?;
                    crate::video::video_contact_strip_cached(
                        &read_path,
                        stamp,
                        fit,
                        disk_cache.as_deref(),
                        &read_stop,
                    )
                })
                .await;
            this.update_in(cx, |this, window, cx| {
                let matches = this
                    .hover_strip_load
                    .as_ref()
                    .is_some_and(|(held, _)| *held == path);
                if matches {
                    this.hover_strip_load = None;
                    if let Some(strip) = strip
                        && strip.frames.len() > 1
                    {
                        this.hover_strip = Some((path, strip.frames));
                        cx.notify();
                    }
                } else if let Some(strip) = strip {
                    for image in strip.frames {
                        cx.drop_image(image, Some(window));
                    }
                }
            })
        });
        self.hover_strip_load = Some((key, Load { _task: task, stop }));
    }

    fn hover(
        &mut self,
        tile: usize,
        path: Arc<Path>,
        is_video: bool,
        hovered: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let now = match (hovered, self.hovered_tile) {
            (true, _) => Some(tile),
            (false, Some(was)) if was == tile => None,
            (false, other) => other,
        };
        let scrub_cleared = if !hovered && self.scrub.is_some_and(|(n, _)| n == tile) {
            self.scrub = None;
            true
        } else {
            false
        };
        if hovered && is_video {
            self.load_hover_strip(path, window, cx);
        } else if now != self.hovered_tile {
            self.clear_hover_strip(Some(window), cx);
        }
        if now != self.hovered_tile || scrub_cleared {
            self.hovered_tile = now;
            cx.notify();
        }
    }

    fn scrub_video(&mut self, tile: usize, frame_idx: usize, cx: &mut Context<Self>) {
        if self.scrub != Some((tile, frame_idx)) {
            self.scrub = Some((tile, frame_idx));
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
    pub(super) fn sync_folder(&mut self, previous: Option<HeldNode>, cx: &mut Context<Self>) {
        let state = self.state.read(cx);
        let mut same = false;
        self.folder = state
            .current_node()
            .filter(|_| state.stage_view() == StageView::Folder)
            .map(|(e, id)| {
                let mut folder = Folder::new(e, id);
                same = self
                    .folder
                    .as_ref()
                    .is_some_and(|was| folder.carry_focus(was, e));
                if !same
                    && let Some(child) = previous.and_then(|node| e.tree().node(node))
                    && e.tree().parent(child) == Some(id)
                    && let Some(ix) = folder.entries(e).position(child)
                {
                    folder.focus(ix, e);
                }
                folder
            });
        if !same {
            self.scroll = UniformListScrollHandle::new();
            self.groups.forget();
            self.grouped_paths.clear();
            self.grouped_folder = None;
            self.grouped_from = None;
            self.ungrouped_for = None;
            self.grid = None;
            self.laid_out_in = None;
            self.first_drawn = None;
            self.drawn = 0..0;
            self.ring = false;
        }
        let shows_tiles = state.folder_layout() == FolderLayout::Gallery;
        if !same
            || state.folder_layout() != FolderLayout::Gallery
            || self
                .folder
                .as_ref()
                .zip(state.explorer())
                .is_some_and(|(f, e)| f.entries(e).len() == 0)
        {
            for load in self.loading.values() {
                load.stop.store(true, Ordering::Relaxed);
            }
            self.clear_hover_strip(None, cx);
        }
        if !same || !shows_tiles {
            // The tile it plays from is not on screen, nor its button.
            self.stop_audition();
        }
        self.stop_a_sound_left_behind(cx);
        self.reveal |= !same || self.focus_was_on_screen();
        cx.notify();
    }

    pub(super) fn holds_folder(&self) -> bool {
        self.folder.is_some()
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
        if let Some(layout) = self.grouped_layout(self.state.read(cx)).cloned() {
            self.move_grouped_focus(&layout, motion, cx);
            return self.key_pressed(cx);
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

    /// [`Gallery::move_focus`] over the groups, by the tiles they draw.
    fn move_grouped_focus(
        &mut self,
        layout: &GroupLayout,
        motion: TileMotion,
        cx: &mut Context<Self>,
    ) {
        let page = self.grid.map_or(1, |grid| grid.page());
        let motion = match motion {
            TileMotion::PageUp(_) => TileMotion::PageUp(page),
            TileMotion::PageDown(_) => TileMotion::PageDown(page),
            motion => motion,
        };
        let from = self
            .focused_item(self.state.read(cx))
            .and_then(|item| layout.slot_of(item));
        let to = match from {
            Some(from) => layout.step(motion, from),
            None if motion == TileMotion::Last => layout.slots.len().saturating_sub(1),
            None => 0,
        };
        if let Some(slot) = layout.slots.get(to) {
            self.focus_item(slot.item, cx);
        }
    }

    /// Gives focus to this one of the items grouped, if it is still there.
    fn focus_item(&mut self, item: usize, cx: &mut Context<Self>) {
        let Some(&node) = self.grouped_items.get(item) else {
            return;
        };
        if let Some(folder) = &mut self.folder {
            if let Some(e) = self.state.read(cx).explorer()
                && let Some(id) = e.tree().node(node)
                && let Some(place) = folder.entries(e).position(id)
            {
                folder.focus(place, e);
            }
        } else {
            self.state
                .update(cx, |state, cx| state.focus_tile(node, cx));
        }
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

    pub(crate) fn pointed_node(&self, cx: &App) -> Option<HeldNode> {
        let state = self.state.read(cx);
        if let Some(folder) = &self.folder {
            let explorer = state.explorer()?;
            let id = folder.entries(explorer).get(folder.focused()?)?;
            Some(explorer.tree().hold(id))
        } else {
            state.tile()
        }
    }

    pub(super) fn open_focused(&mut self, cx: &mut Context<Self>) {
        // Never a file folded behind its stack: the one the stack shows.
        let shown = self
            .grouped_layout(self.state.read(cx))
            .zip(self.focused_item(self.state.read(cx)))
            .and_then(|(layout, item)| Some(layout.slots[layout.slot_of(item)?].item));
        if let Some(item) = shown {
            self.focus_item(item, cx);
        }
        let state = self.state.read(cx);
        if !self.is_showing(state) {
            return;
        }
        if let Some(folder) = &self.folder {
            let node = state.explorer().and_then(|e| {
                let id = folder.entries(e).get(folder.focused().unwrap_or(0))?;
                Some(e.tree().hold(id))
            });
            if let Some(node) = node {
                self.state.update(cx, |state, cx| state.navigate(node, cx));
            }
        } else {
            self.state.update(cx, AppState::open_focus_tile);
        }
    }

    fn open(
        &mut self,
        entry: Entry,
        event: &ClickEvent,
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
                node,
                parent,
            } => {
                let state = self.state.read(cx);
                let Some(folder) = self.folder.as_mut().filter(|f| f.is_current(state)) else {
                    return;
                };
                let Some(e) = state.explorer() else {
                    return;
                };
                let id = e.tree().node(node);
                if folder.node != parent || id.is_none() || folder.entries(e).get(index) != id {
                    return;
                }
                folder.focus(index, e);
                if event.is_keyboard() || event.click_count() == 2 {
                    self.state.update(cx, |state, cx| state.navigate(node, cx));
                }
                cx.notify();
            }
        }
        window.focus(&self.focus, cx);
    }

    // Layout and drawing

    /// The grid as this frame lays it out: kept for the keys, the scroll
    /// held on what was on screen when a rescan moved it or the tiles' size
    /// or the columns changed, and the focused tile scrolled into view when
    /// asked.
    fn laid_out(&mut self, grid: Grid, cx: &mut Context<Self>) {
        let state = self.state.read(cx);
        let focused = self.focused_place(state);
        let tree = state.gallery_version().0;
        self.drew = Drew::Grid;
        if self.laid_out_in.is_some_and(|(was, _)| was != tree) {
            self.follow_rescan(focused, state);
        }
        self.laid_out_in = Some((tree, focused));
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

    /// The focused tile, if it was on screen, stays where it stood after a
    /// rescan put other files before it; otherwise the first tile does. At
    /// the very top the new files show.
    fn follow_rescan(&self, focused: Option<usize>, state: &AppState) {
        let (Some(grid), Some((first, file))) = (self.grid, &self.first_drawn) else {
            return;
        };
        let (_, was_focused) = self.laid_out_in.unwrap_or_default();
        let anchor = if self.focus_was_on_screen() {
            was_focused.zip(focused)
        } else {
            self.place_of(file, state).map(|place| (*first, place))
        };
        let handle = &self.scroll.0.borrow().base_handle;
        let offset = handle.offset();
        if let Some((from, to)) = anchor
            && offset.y < px(0.)
        {
            let top = |place| grid.row_height * count(grid.row_of(place));
            let scrolled = top(to) - top(from) - offset.y;
            handle.set_offset(point(offset.x, -scrolled.max(px(0.))));
        }
    }

    fn place_of(&self, file: &Path, state: &AppState) -> Option<usize> {
        let explorer = state.explorer()?;
        let id = explorer.tree().find_abs(file)?;
        if let Some(folder) = &self.folder {
            return folder.entries(explorer).position(id);
        }
        if let Some(order) = state.gallery_order_live() {
            return order
                .iter()
                .position(|&h| explorer.tree().node(h) == Some(id));
        }
        explorer.gallery_position(id)
    }

    fn focus_was_on_screen(&self) -> bool {
        if let Drew::Groups { focused_row } = self.drew {
            let row = focused_row.zip(self.grid);
            return row.is_some_and(|(row, grid)| self.groups.shows_row(row, grid.viewport));
        }
        let focused = self.laid_out_in.and_then(|(_, focused)| focused);
        let scrolled = -self.scroll.0.borrow().base_handle.offset().y;
        self.grid
            .zip(focused)
            .is_some_and(|(grid, place)| is_on_screen(grid, scrolled, place))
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
        let focused = focused.filter(|&index| is_on_screen(was, scrolled, index));
        let scrolled = if let Some(index) = focused {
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
        let first = range.start * grid.columns;
        self.first_drawn = {
            let state = self.state.read(cx);
            Items::for_state(state, self.folder.as_ref()).and_then(|items| {
                let id = items.from(first).next()?;
                let explorer = state.explorer()?;
                Some((first, explorer.tree().abs_path(id)))
            })
        };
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
        let focus = folder
            .focused()
            .and_then(|ix| folder.entries(explorer).get(ix));
        let columns = Columns::for_width(grid.tile.width, window.rem_size());
        Items::new(explorer, Some(folder))
            .from(range.start * grid.columns)
            .take(range.len())
            .enumerate()
            .map(|(offset, id)| {
                let entry = Entry::Child {
                    index: range.start + offset,
                    parent: folder.node,
                    node: explorer.tree().hold(id),
                };
                folder::details_row(
                    explorer,
                    &state_entity,
                    folder::DetailsRow {
                        id,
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

    fn tile_look(
        &mut self,
        ix: usize,
        path: &Arc<Path>,
        kind: Option<Kind>,
    ) -> Option<thumbs::Look> {
        let mut look = if path.is_absolute() && kind.is_none_or(|k| k == Kind::File) {
            self.thumbs.get(path)
        } else {
            Some(thumbs::Look::Icon)
        };
        if self.hovered_tile == Some(ix)
            && let Some((strip_path, strip_frames)) = &self.hover_strip
            && strip_path == path
            && let Some(thumbs::Look::Video { frames, .. }) = &mut look
        {
            frames.clone_from(strip_frames);
        }
        look
    }

    /// The tile of `node`, the item at the ungrouped place `index`, drawn at
    /// the row and column `at`.
    #[expect(
        clippy::too_many_arguments,
        reason = "one call site for each way tiles are laid out"
    )]
    fn build_tile(
        &mut self,
        node: HeldNode,
        index: usize,
        at: (usize, usize),
        grid: Grid,
        ring: bool,
        focus: Option<HeldNode>,
        cx: &Context<Self>,
    ) -> Option<Tile> {
        let state_entity = self.state.clone();
        let state = self.state.read(cx);
        let explorer = state.explorer()?;
        let tree = explorer.tree();
        let id = tree.node(node)?;
        let ix = id.index();
        let kind = self.folder.is_some().then(|| tree.kind(id));
        let path: Arc<Path> = tree.abs_path(id).into();
        let look = self.tile_look(ix, &path, kind);
        let is_video = matches!(look, Some(thumbs::Look::Video { .. }));
        let folder = self.folder.as_ref();
        let folder_count = (kind == Some(Kind::Dir)
            && (!tree.is_partial(id) || explorer.visible_child_count(id) > 0))
            .then(|| explorer.visible_child_count(id));
        let reveal_check =
            self.hovered_tile == Some(ix) || (folder.is_some() && state.selected_count() > 0);
        let entry = match folder {
            Some(f) => Entry::Child {
                index,
                parent: f.node,
                node,
            },
            None => Entry::Checked(node),
        };
        let menu_state = state_entity.clone();
        let check_state = state_entity;
        let is_audio = path.is_absolute()
            && kind.is_none_or(|k| k == Kind::File)
            && matches!(look, Some(thumbs::Look::Audio { .. }));
        let playing_this = is_audio && self.audio_engine.is_playing_path(&path);
        let hover_path = Arc::clone(&path);
        let tile = Tile::new(
            ix,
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
                check_state.update(cx, |s, cx| s.toggle_tile_check(node, cx));
            },
        )
        .on_hover(cx.listener(move |this, entered: &bool, window, cx| {
            this.hover(ix, Arc::clone(&hover_path), is_video, *entered, window, cx);
        }))
        .current(state.current() == Some(node) || (folder.is_some() && focus == Some(node)))
        .cut(state.is_path_cut(&path))
        .focus(match (focus == Some(node), ring) {
            (false, _) => Focus::Elsewhere,
            (true, false) => Focus::Here,
            (true, true) => Focus::Ringed,
        })
        .at(at.0, at.1)
        .drag(
            (explorer.tree().is_joined() || explorer.tree().root_path().is_absolute()).then(|| {
                let state = self.state.clone();
                crate::drag::DraggedItems::for_node(state, explorer.tree(), node, false)
            }),
        )
        .context_menu(move |menu, _, cx| {
            build_node_menu(menu, &menu_state, node, IndexMenuActions::default(), cx)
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
            let scrub_idx = self
                .scrub
                .and_then(|(tile, frame)| (tile == ix).then_some(frame));
            let gallery_weak = cx.weak_entity();
            tile.scrub(scrub_idx, move |frame_idx, _, cx| {
                drop(gallery_weak.update(cx, |this, cx| {
                    this.scrub_video(ix, frame_idx, cx);
                }));
            })
        } else {
            tile
        };
        Some(tile)
    }

    pub(crate) fn release_audition(&mut self, paths: &[PathBuf]) {
        self.audition.release(paths);
    }

    pub(crate) fn stop_audition(&mut self) {
        self.audition.stop();
    }

    fn stop_a_sound_left_behind(&mut self, cx: &App) {
        let Some(playing) = self.audition.path() else {
            return;
        };
        if self.place_of(&playing, self.state.read(cx)).is_none() {
            self.stop_audition();
        }
    }

    fn toggle_inline_audition(&mut self, path: Arc<Path>, cx: &mut Context<Self>) {
        self.audition.toggle(path, 0, |this| &mut this.audition, cx);
    }

    fn render_tile_rows(
        &mut self,
        range: Range<usize>,
        grid: Grid,
        window: &Window,
        cx: &Context<Self>,
    ) -> Vec<AnyElement> {
        let first = range.start * grid.columns;
        let nodes: Vec<HeldNode> = {
            let state = self.state.read(cx);
            let Some(explorer) = state.explorer() else {
                return Vec::new();
            };
            let Some(items) = Items::for_state(state, self.folder.as_ref()) else {
                return Vec::new();
            };
            items
                .from(first)
                .take(range.len() * grid.columns)
                .map(|id| explorer.tree().hold(id))
                .collect()
        };
        let (focus, ring) = self.focus_drawn(window, cx);
        let mut files = (first..).zip(nodes);
        range
            .map(|row| {
                let tiles: Vec<Tile> = (0..grid.columns)
                    .map_while(|column| Some((column, files.next()?)))
                    .filter_map(|(column, (index, node))| {
                        self.build_tile(node, index, (row, column), grid, ring, focus, cx)
                    })
                    .collect();
                tile_row(row, grid, tiles)
            })
            .collect()
    }

    /// The file whose tile has focus, and whether it shows the ring.
    fn focus_drawn(&self, window: &Window, cx: &App) -> (Option<HeldNode>, bool) {
        let state = self.state.read(cx);
        let focus = match (&self.folder, state.explorer()) {
            (Some(f), Some(e)) => f.focused().and_then(|ix| {
                let id = f.entries(e).get(ix)?;
                Some(e.tree().hold(id))
            }),
            _ => state.tile(),
        };
        (focus, self.ring && self.focus.is_focused(window))
    }

    /// The groups in a pane of this size: topic headers and rows of tiles,
    /// those on screen alone built.
    fn render_groups(
        &mut self,
        pane: Size<Pixels>,
        tile_size: f32,
        scale: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let grid = Grid::with_minimum(pane, self.grouped_items.len(), scale, px(tile_size));
        self.grid = Some(grid);
        let metrics = RowMetrics {
            columns: grid.columns,
            width: pane.width,
            tiles_height: grid.row_height,
        };
        let Some(layout) = self.groups.lay_out(metrics) else {
            return div().into_any_element();
        };
        let focused = self.focused_item(self.state.read(cx));
        let focused = focused.and_then(|item| layout.slot_of(item));
        let focused_row = focused.map(|slot| layout.row_of(slot));
        self.drew = Drew::Groups { focused_row };
        if std::mem::take(&mut self.reveal)
            && let Some(row) = focused_row
        {
            self.groups
                .scroll()
                .scroll_to_item(row, ScrollStrategy::Nearest);
        }
        let sizes = Rc::clone(&layout.sizes);
        v_virtual_list(
            cx.entity(),
            "groups",
            sizes,
            move |this, rows, window, cx| this.render_group_rows(rows, &layout, grid, window, cx),
        )
        .track_scroll(self.groups.scroll())
        .pb(GAP)
        .into_any_element()
    }

    fn render_group_rows(
        &mut self,
        rows: Range<usize>,
        layout: &GroupLayout,
        grid: Grid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        self.drawn = rows.clone();
        if !self.is_showing(self.state.read(cx)) {
            return Vec::new();
        }
        self.queue_pump(window, cx);
        let (focus, ring) = self.focus_drawn(window, cx);
        rows.filter_map(|row| match layout.rows.get(row)? {
            &GroupRow::Topic(ix) => {
                let (topic, closed) = self.groups.topic(ix)?;
                let gallery = cx.weak_entity();
                let id = ("gallery-topic-header", ix);
                Some(topic_header(
                    id,
                    topic,
                    closed,
                    move |_, cx| {
                        let _alive = gallery.update(cx, |this, cx| {
                            this.groups.toggle_topic(ix);
                            cx.notify();
                        });
                    },
                    cx,
                ))
            }
            GroupRow::Tiles(slots) => {
                let tiles = layout.slots[slots.clone()]
                    .iter()
                    .enumerate()
                    .filter_map(|(column, slot)| {
                        let node = *self.grouped_items.get(slot.item)?;
                        let tile =
                            self.build_tile(node, slot.item, (row, column), grid, ring, focus, cx)?;
                        Some(Self::in_stack(tile, slot, cx))
                    })
                    .collect();
                Some(tile_row(row, grid, tiles))
            }
        })
        .collect()
    }

    /// `tile` with what its stack adds: a badge on the first of it, and an
    /// inset on the others.
    fn in_stack(tile: Tile, slot: &Slot, cx: &Context<Self>) -> Tile {
        if slot.role == SlotRole::Member {
            return tile.stack_member();
        }
        let Some((stack, size, open)) = slot.role.badge() else {
            return tile;
        };
        let gallery = cx.weak_entity();
        tile.stack_badge(stack, size, open, move |_, cx| {
            let _alive = gallery.update(cx, |this, cx| {
                this.groups.toggle_stack(stack);
                cx.notify();
            });
        })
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
    fn wanted(&mut self, cx: &App) -> Vec<Want> {
        let state = self.state.read(cx);
        let (Some(grid), Some(explorer)) = (self.grid, state.explorer()) else {
            return Vec::new();
        };
        if !self.is_showing(state)
            || self.folder.is_some() && state.folder_layout() != FolderLayout::Gallery
        {
            return Vec::new();
        }
        let ids: Vec<NodeId> = if let Some(layout) = self.grouped_layout(state) {
            layout
                .slots_around(self.drawn.clone())
                .filter_map(|slot| explorer.tree().node(*self.grouped_items.get(slot.item)?))
                .collect()
        } else {
            let Some(items) = Items::for_state(state, self.folder.as_ref()) else {
                return Vec::new();
            };
            let drawn = self.drawn.start.min(grid.rows)..self.drawn.end.min(grid.rows);
            let below = drawn.end..(drawn.end + 1).min(grid.rows);
            let above = drawn.start.saturating_sub(1)..drawn.start;
            [drawn, below, above]
                .into_iter()
                .flat_map(|rows| {
                    let count = rows.len() * grid.columns;
                    items.from(rows.start * grid.columns).take(count)
                })
                .collect()
        };
        let tree = explorer.tree();
        let generation = state.gallery_version().0;
        let fit = grid.thumbnail_box();
        let (ids, paths): (Vec<NodeId>, Vec<Arc<Path>>) = ids
            .into_iter()
            .filter(|&id| self.folder.is_none() || tree.kind(id) == Kind::File)
            .map(|id| (id, tree.abs_path(id).into()))
            .filter(|(_, path): &(NodeId, Arc<Path>)| path.is_absolute())
            .unzip();
        let count = self.thumbs.affordable(&paths, fit);
        ids.into_iter()
            .zip(paths)
            .take(count)
            .filter_map(|(id, path)| {
                let Reading { held } = self.thumbs.wants(&path, generation, fit)?;
                Some(Want {
                    path,
                    name: tree.name(id).to_owned().into(),
                    held,
                    fit,
                    tree: generation,
                })
            })
            .collect()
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
    Checked(HeldNode),
    Child {
        index: usize,
        parent: HeldNode,
        node: HeldNode,
    },
}

/// Random access into either source, without materializing the checked set
/// or walking offscreen siblings to find the first row of the viewport.
enum Items<'a> {
    Checked(&'a Explorer),
    Ordered(&'a Explorer, Vec<HeldNode>),
    Children(folder::Entries<'a>),
}

impl<'a> Items<'a> {
    fn new(e: &'a Explorer, folder: Option<&'a Folder>) -> Self {
        folder.map_or(Self::Checked(e), |f| Self::Children(f.entries(e)))
    }
    fn for_state(state: &'a AppState, folder: Option<&'a Folder>) -> Option<Self> {
        let e = state.explorer()?;
        if let Some(f) = folder {
            Some(Self::Children(f.entries(e)))
        } else if let Some(order) = state.gallery_order_live() {
            Some(Self::Ordered(e, order))
        } else {
            Some(Self::Checked(e))
        }
    }
    fn len(&self) -> usize {
        match self {
            Self::Checked(e) => e.gallery_len(),
            Self::Ordered(_, order) => order.len(),
            Self::Children(entries) => entries.len(),
        }
    }
    fn from<'b>(&'b self, start: usize) -> Box<dyn Iterator<Item = NodeId<'a>> + 'b> {
        match self {
            Self::Checked(e) => Box::new(e.gallery_from(start)),
            Self::Ordered(e, order) => Box::new(
                order
                    .iter()
                    .skip(start)
                    .copied()
                    .filter_map(|held| e.tree().node(held)),
            ),
            Self::Children(entries) => Box::new(entries.from(start)),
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

fn is_on_screen(grid: Grid, scrolled: Pixels, index: usize) -> bool {
    let top = grid.row_height * count(grid.row_of(index)) - scrolled;
    top + grid.row_height > px(0.) && top < grid.viewport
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
        let tiles = Items::for_state(state, folder.map(|(f, _)| f)).map_or(0, |items| items.len());
        let folder_id = folder.and_then(|(f, e)| Some((e, e.tree().node(f.node)?)));
        let options = folder_id.map(|(e, id)| folder::Options::new(e, id));
        let folder_bar = folder_id.map(|(e, id)| folder::FolderToolbar {
            layout: folder_layout,
            total: e.visible_child_count(id),
            filtered: e.is_filter_active(),
            follow: state
                .can_follow_folder()
                .then(|| state.is_following_folder()),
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

    fn why_ungrouped(&self, list: bool) -> Option<&'static str> {
        let groups = !list && self.groups.mode() != ResultGrouping::None;
        self.ungrouped_for.filter(|_| groups)
    }

    fn row_count(&self, laid_out: Grid, grouped: bool) -> usize {
        let groups = self.groups.layout().filter(|_| grouped);
        groups.map_or(laid_out.rows, |groups| groups.rows.len())
    }

    fn render_toolbar(&self, snap: &RenderState, cx: &Context<Self>) -> impl IntoElement + use<> {
        let grouping = self.search_store.is_some().then(|| {
            let entity = cx.weak_entity();
            folder::GroupingControl {
                active: self.groups.mode(),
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
                count_override: self.why_ungrouped(snap.list).map(str::to_owned),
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
        let mode = if snap.list {
            ResultGrouping::None
        } else {
            self.groups.mode()
        };
        if mode != ResultGrouping::None {
            self.ensure_centroids_loaded(cx);
            self.find_groups(cx);
        }
        let grouped = mode != ResultGrouping::None && self.groups.found().is_some();
        let tiles = snap.tiles;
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
            .when_some(self.grid.filter(|_| !list), |grid, laid_out| {
                grid.aria_row_count(self.row_count(laid_out, grouped))
                    .aria_column_count(laid_out.columns)
            })
            .relative()
            .size_full()
            .capture_any_mouse_down(cx.listener(|this, _, _, cx| this.pointer_down(cx)))
            .child(container_query(move |size, window, cx| {
                if grouped {
                    return entity.update(cx, |this, cx| {
                        this.render_groups(size, tile_size, scale, cx)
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
            .map(|body| {
                if grouped {
                    body.vertical_scrollbar(self.groups.scroll())
                } else {
                    body.vertical_scrollbar(&self.scroll)
                }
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

/// One row of the grid.
fn tile_row(row: usize, grid: Grid, tiles: Vec<Tile>) -> AnyElement {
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
}

#[cfg(test)]
mod tests {
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AnyWindowHandle, TestAppContext};

    use super::*;
    use crate::AppView;
    use crate::testing::{Indexed, along, click_row, node_at, press_and_release};
    use explorer::KindFilter;

    /// A folder of `shots` pictures all but alike, whose names sort first,
    /// and two notes on another topic.
    fn seed(shots: usize) -> Indexed {
        let names: Vec<String> = (0..shots).map(|n| format!("beach_{n:03}.png")).collect();
        let mut files: Vec<(&str, Vec<f32>)> = names
            .iter()
            .enumerate()
            .map(|(n, name)| (name.as_str(), along(0, 1, if n == 0 { 1.0 } else { 0.98 })))
            .collect();
        files.push(("studio_mix.txt", along(4, 5, 0.85)));
        files.push(("studio_notes.txt", along(4, 5, 1.0)));
        Indexed::new(&files)
    }

    type Opened = (AnyWindowHandle, Entity<AppView>, Entity<Gallery>);

    /// The folder's gallery, grouped.
    fn open_grouped(cx: &mut TestAppContext, seeded: &Indexed, mode: ResultGrouping) -> Opened {
        let (handle, view) = seeded.open(cx, FolderLayout::Gallery);
        let gallery = cx.read_entity(&view, |v, cx| v.stage_entity().read(cx).gallery().clone());
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.find("gallery-grouping").visible());
            gallery.update(cx, |g, cx| g.set_grouping(mode, cx));
        })
        .unwrap();
        cx.run_until_parked();
        (handle, view, gallery)
    }

    /// Draws a frame and gives the slots of the grouped gallery in it.
    fn drawn_slots(
        cx: &mut TestAppContext,
        handle: AnyWindowHandle,
        gallery: &Entity<Gallery>,
    ) -> Vec<Slot> {
        cx.update_window(handle, |_, w, cx| w.render_frame(cx))
            .unwrap();
        cx.read_entity(gallery, |g, _| g.groups.layout().unwrap().slots.clone())
    }

    /// The name of the item in this slot.
    fn name_in(cx: &mut TestAppContext, gallery: &Entity<Gallery>, slot: Slot) -> String {
        cx.read_entity(gallery, |g, cx| {
            let state = g.state.read(cx);
            let tree = state.explorer().unwrap().tree();
            tree.name(tree.node(g.grouped_items[slot.item]).unwrap())
                .to_owned()
        })
    }

    #[gpui_kit::test]
    fn a_badge_opens_a_stack_and_a_header_closes_a_topic(cx: &mut TestAppContext) {
        let seeded = seed(3);
        let (handle, _, gallery) = open_grouped(cx, &seeded, ResultGrouping::Stacks);
        let slots = drawn_slots(cx, handle, &gallery);
        assert_eq!(slots.len(), 3, "a stack and two notes");
        let (stack, ..) = slots[0].role.badge().expect("the pictures stack");
        cx.update_window(handle, |_, w, cx| {
            w.click(("gallery-stack-badge", stack), cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(drawn_slots(cx, handle, &gallery).len(), 5);

        gallery.update(cx, |g, cx| g.set_grouping(ResultGrouping::Topics, cx));
        cx.run_until_parked();
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.click(("gallery-topic-header", 0usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert!(cx.read_entity(&gallery, |g, _| g.groups.topic(0).unwrap().1));
        assert!(drawn_slots(cx, handle, &gallery).len() < 5);
    }

    #[gpui_kit::test]
    fn a_key_on_a_header_closes_or_opens_its_topic_once(cx: &mut TestAppContext) {
        let (handle, _, gallery) = open_grouped(cx, &seed(3), ResultGrouping::Topics);
        let closed =
            |cx: &mut TestAppContext| cx.read_entity(&gallery, |g, _| g.groups.topic(0).unwrap().1);
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.click(("gallery-topic-header", 0usize), cx);
        })
        .unwrap();
        assert!(closed(cx));
        cx.update(App::clear_key_bindings);
        for (key, closes) in [("enter", false), ("space", true)] {
            press_and_release(cx, handle, key);
            assert_eq!(closed(cx), closes, "{key}");
        }
    }

    #[gpui_kit::test]
    fn a_key_on_a_badge_opens_or_closes_its_stack_once(cx: &mut TestAppContext) {
        const BADGE_AFTER_THE_TOOLBAR: usize = 10;
        let (handle, _, gallery) = open_grouped(cx, &seed(3), ResultGrouping::Stacks);
        cx.update(App::clear_key_bindings);
        cx.update_window(handle, |_, w, cx| {
            w.focus(&gallery.read(cx).focus.clone(), cx);
            w.render_frame(cx);
            for _ in 0..BADGE_AFTER_THE_TOOLBAR {
                w.focus_next(cx);
            }
        })
        .unwrap();
        for (key, slots) in [("enter", 5), ("space", 3)] {
            press_and_release(cx, handle, key);
            assert_eq!(drawn_slots(cx, handle, &gallery).len(), slots, "{key}");
        }
    }

    #[gpui_kit::test]
    fn a_grouping_without_an_index_says_so_and_groups_nothing(cx: &mut TestAppContext) {
        let why = |cx: &mut TestAppContext, seeded: &Indexed| {
            let (_, _, gallery) = open_grouped(cx, seeded, ResultGrouping::Topics);
            cx.read_entity(&gallery, |g, _| {
                (g.groups.found().is_some(), g.why_ungrouped(false))
            })
        };
        assert_eq!(why(cx, &seed(3)), (true, None));

        let never = Indexed::new(&[]);
        std::fs::write(never.root.join("a.txt"), "a").unwrap();
        assert_eq!(why(cx, &never), (false, Some(NOT_INDEXED)));

        let damaged = seed(3);
        let profile = crate::search::resolve_profile(Some(damaged.store.path()), None);
        let index = crate::search::index_path(damaged.store.path(), profile, &damaged.root);
        assert!(index.is_file(), "{index:?}");
        std::fs::write(index, "not a database, of any length").unwrap();
        assert_eq!(why(cx, &damaged), (false, Some(UNREADABLE)));
    }

    #[gpui_kit::test]
    fn a_folder_is_not_said_to_lack_an_index_it_has(cx: &mut TestAppContext) {
        let seeded = seed(3);
        std::fs::write(seeded.root.join("new.txt"), "new").unwrap();
        let (handle, view, gallery) = open_grouped(cx, &seeded, ResultGrouping::Topics);
        let state = cx.read_entity(&view, |view, _| view.state().clone());
        let why = |cx: &mut TestAppContext| {
            cx.update_window(handle, |_, w, cx| w.render_frame(cx))
                .unwrap();
            cx.run_until_parked();
            cx.read_entity(&gallery, |g, _| g.why_ungrouped(false))
        };
        for query in ["new.txt", "nothing has this name", ""] {
            state.update(cx, |state, cx| state.set_query(query, cx));
            assert_eq!(why(cx), None, "filtered by {query:?}");
        }

        let other = tempfile::tempdir().unwrap();
        let other = explorer::canonical(other.path()).unwrap();
        std::fs::write(other.join("a.txt"), "a").unwrap();
        state.update(cx, |state, cx| {
            state.open_paths(vec![other.clone()], Vec::new(), cx);
        });
        cx.run_until_parked();
        click_row(cx, handle, &view, &other);
        assert_eq!(why(cx), Some(NOT_INDEXED));
        click_row(cx, handle, &view, &seeded.root);
        let at_once = cx.read_entity(&gallery, |g, _| g.why_ungrouped(false));
        assert_eq!(at_once, None, "that was the other folder's");

        let profile = crate::search::resolve_profile(Some(seeded.store.path()), None);
        let damaged = crate::search::index_path(seeded.store.path(), profile, &other);
        std::fs::write(damaged, "not a database, of any length").unwrap();
        gallery.update(cx, Gallery::invalidate_centroids);
        assert_eq!(why(cx), None, "its own index is sound");
        click_row(cx, handle, &view, &other);
        assert_eq!(why(cx), Some(UNREADABLE));
    }

    #[gpui_kit::test]
    fn every_tile_is_in_a_row_the_grid_counts(cx: &mut TestAppContext) {
        let seeded = seed(3);
        let (handle, _, gallery) = open_grouped(cx, &seeded, ResultGrouping::Topics);
        let slots = drawn_slots(cx, handle, &gallery);
        cx.read_entity(&gallery, |g, _| {
            let layout = g.groups.layout().unwrap();
            assert!(g.groups.topic(1).is_some(), "two topics");
            let last = layout.row_of(slots.len() - 1);
            assert!(last < g.row_count(g.grid.unwrap(), true), "{last}");
        });
    }

    #[gpui_kit::test]
    fn a_tile_after_a_stack_opens_its_own_file(cx: &mut TestAppContext) {
        let seeded = seed(3);
        for mode in [ResultGrouping::Stacks, ResultGrouping::Topics] {
            let (handle, view, gallery) = open_grouped(cx, &seeded, mode);
            drawn_slots(cx, handle, &gallery);
            let notes = node_at(cx, &view, &seeded.root.join("studio_notes.txt"));
            cx.update_window(handle, |_, w, cx| {
                w.double_click(("folder-entry", notes.index()), cx);
            })
            .unwrap();
            cx.run_until_parked();
            cx.read_entity(&view, |v, cx| {
                let state = v.state().read(cx);
                let now = (state.stage_view(), state.current());
                assert_eq!(now, (StageView::FolderFile, Some(notes)), "{mode:?}");
            });
        }
    }

    #[gpui_kit::test]
    fn the_tiles_drawn_after_a_long_stack_are_read(cx: &mut TestAppContext) {
        // More pictures than a screen of tiles, folded into the first.
        let seeded = seed(60);
        let (handle, _, gallery) = open_grouped(cx, &seeded, ResultGrouping::Stacks);
        assert_eq!(drawn_slots(cx, handle, &gallery).len(), 3);
        cx.run_until_parked();
        let read = gallery.update(cx, |g, _| {
            ["beach_000.png", "studio_mix.txt", "studio_notes.txt"]
                .map(|name| g.thumbs.get(&seeded.root.join(name).into()).is_some())
        });
        assert_eq!(read, [true; 3]);
    }

    #[gpui_kit::test]
    fn the_arrows_step_over_what_a_stack_folds_away(cx: &mut TestAppContext) {
        let seeded = seed(3);
        let (handle, _, gallery) = open_grouped(cx, &seeded, ResultGrouping::Stacks);
        let slots = drawn_slots(cx, handle, &gallery);
        let focused = |cx: &mut TestAppContext| {
            let item = cx.read_entity(&gallery, |g, cx| g.focused_item(g.state.read(cx)));
            slots.iter().position(|slot| Some(slot.item) == item)
        };
        let step = |cx: &mut TestAppContext, motion| {
            gallery.update(cx, |g, cx| g.move_focus(motion, cx));
            focused(cx)
        };
        assert_eq!(step(cx, TileMotion::First), Some(0));
        assert_eq!(step(cx, TileMotion::Next), Some(1));
        assert_eq!(name_in(cx, &gallery, slots[1]), "studio_mix.txt");
        assert_eq!(step(cx, TileMotion::Previous), Some(0));
        assert_eq!(step(cx, TileMotion::Last), Some(2));
    }

    #[gpui_kit::test]
    fn groups_found_again_leave_the_view_and_the_focus_where_they_are(cx: &mut TestAppContext) {
        let seeded = seed(1);
        let names: Vec<String> = (0..60).map(|n| format!("walk_{n:02}.txt")).collect();
        let more: Vec<_> = names
            .iter()
            .enumerate()
            .map(|(n, name)| (name.as_str(), along(10 + n, 80, 1.0)))
            .collect();
        seeded.add(&more);
        let (handle, view, gallery) = open_grouped(cx, &seeded, ResultGrouping::Stacks);
        assert_eq!(drawn_slots(cx, handle, &gallery).len(), 63);
        gallery.update(cx, |g, cx| g.move_focus(TileMotion::First, cx));
        drawn_slots(cx, handle, &gallery);
        let scrolled = |cx: &mut TestAppContext| {
            drawn_slots(cx, handle, &gallery);
            gallery.update(cx, |g, _| g.groups.scroll().offset().y)
        };
        assert_eq!(scrolled(cx), px(0.));
        gallery.update(cx, |g, cx| {
            g.groups.scroll().set_offset(point(px(0.), px(-900.)));
            cx.notify();
        });
        assert_eq!(scrolled(cx), px(-900.));

        // The index changes, and a file is checked.
        let loads = cx.read_entity(&gallery, |g, _| g.centroid_loads);
        gallery.update(cx, Gallery::invalidate_centroids);
        cx.run_until_parked();
        assert!(cx.read_entity(&gallery, |g, _| g.centroid_loads) > loads);
        let walk = node_at(cx, &view, &seeded.root.join("walk_30.txt"));
        view.update(cx, |view, cx| {
            let state = view.state().clone();
            state.update(cx, |state, cx| {
                state.toggle_tile_check(walk, cx);
            });
        });
        cx.run_until_parked();
        assert_eq!(scrolled(cx), px(-900.));

        // Wider tiles: the file at the top stays there.
        let top = |cx: &mut TestAppContext| {
            drawn_slots(cx, handle, &gallery);
            let slot = gallery.update(cx, |g, _| g.groups.first_in_view());
            let slots = drawn_slots(cx, handle, &gallery);
            name_in(cx, &gallery, slots[slot.unwrap()])
        };
        let before = top(cx);
        view.update(cx, |view, cx| {
            let state = view.state().clone();
            state.update(cx, |state, cx| state.set_tile_size(320., cx));
        });
        cx.run_until_parked();
        let (row, after) = (4, top(cx));
        let place = |name: &str| names.iter().position(|n| n == name).unwrap();
        assert!(
            place(&before).abs_diff(place(&after)) < row,
            "{before}, then {after}"
        );
    }

    #[gpui_kit::test]
    fn a_rescan_leaves_grouped_tiles_where_they_were_scrolled_to(cx: &mut TestAppContext) {
        let seeded = seed(1);
        let names: Vec<String> = (0..60).map(|n| format!("walk_{n:02}.txt")).collect();
        let more: Vec<_> = names
            .iter()
            .enumerate()
            .map(|(n, name)| (name.as_str(), along(10 + n, 80, 1.0)))
            .collect();
        seeded.add(&more);
        let (handle, view) = seeded.open(cx, FolderLayout::Gallery);
        let gallery = cx.read_entity(&view, |v, cx| v.stage_entity().read(cx).gallery().clone());
        let draw = |cx: &mut TestAppContext| {
            cx.update_window(handle, |_, w, cx| w.render_frame(cx))
                .unwrap();
            cx.run_until_parked();
        };
        draw(cx);
        gallery.update(cx, |g, cx| g.move_focus(TileMotion::First, cx));
        draw(cx);
        gallery.update(cx, |g, cx| g.set_grouping(ResultGrouping::Stacks, cx));
        draw(cx);
        draw(cx);
        let rescanned = |cx: &mut TestAppContext, name: &str, scrolled: f32| {
            gallery.update(cx, |g, cx| {
                g.groups.scroll().set_offset(point(px(0.), px(scrolled)));
                cx.notify();
            });
            draw(cx);
            std::fs::write(seeded.root.join(name), "new").unwrap();
            view.update(cx, |view, cx| {
                let state = view.state().clone();
                state.update(cx, AppState::refresh);
            });
            for _ in 0..3 {
                cx.run_until_parked();
                draw(cx);
            }
            gallery.update(cx, |g, _| g.groups.scroll().offset().y)
        };
        assert_eq!(rescanned(cx, "z_new.txt", -900.), px(-900.));
        assert_eq!(rescanned(cx, "z_newer.txt", -20.), px(0.), "still in view");
    }

    #[gpui_kit::test]
    fn keys_go_by_the_files_while_the_groups_are_found_again(cx: &mut TestAppContext) {
        let seeded = seed(3);
        let (handle, view, gallery) = open_grouped(cx, &seeded, ResultGrouping::Stacks);
        drawn_slots(cx, handle, &gallery);
        let mix = node_at(cx, &view, &seeded.root.join("studio_mix.txt"));
        gallery.update(cx, |g, cx| {
            g.move_focus(TileMotion::First, cx);
            g.move_focus(TileMotion::Next, cx);
        });
        // Sorted the other way, with the old groups still on screen.
        view.update(cx, |view, cx| {
            let state = view.state().clone();
            state.update(cx, |state, cx| {
                state.set_sort(
                    Sort {
                        direction: explorer::Direction::Descending,
                        ..state.sort()
                    },
                    cx,
                );
            });
        });
        gallery.update(cx, Gallery::open_focused);
        cx.run_until_parked();
        cx.read_entity(&view, |v, cx| {
            assert_eq!(v.state().read(cx).current(), Some(mix));
        });
    }

    #[gpui_kit::test]
    fn a_key_between_a_rescan_and_its_frame_opens_the_tile_with_focus(cx: &mut TestAppContext) {
        let seeded = seed(3);
        let (handle, view, gallery) = open_grouped(cx, &seeded, ResultGrouping::Stacks);
        drawn_slots(cx, handle, &gallery);
        gallery.update(cx, |g, cx| g.move_focus(TileMotion::First, cx));
        std::fs::write(seeded.root.join("aaa.txt"), "").unwrap();
        let state = cx.read_entity(&view, |v, _| v.state().clone());
        let first = |state: &AppState| {
            let explorer = state.explorer().unwrap();
            let tree = explorer.tree();
            let folder = tree.folders().next().unwrap();
            tree.name(tree.children(folder)[0]).to_owned()
        };
        let pressed = Rc::new(std::cell::Cell::new(false));
        let press = Rc::clone(&pressed);
        let _key = cx.update(|cx| {
            cx.observe(&state, move |state, cx| {
                if first(state.read(cx)) == "aaa.txt" && !press.replace(true) {
                    gallery.update(cx, Gallery::open_focused);
                }
            })
        });
        cx.update(|cx| state.update(cx, AppState::refresh));
        cx.run_until_parked();
        assert!(pressed.get(), "the new tree landed");
        let title = cx.read_entity(&state, |state, _| state.stage_title());
        assert_eq!(title.as_deref(), Some("beach_000.png"));
    }

    #[gpui_kit::test]
    fn only_a_change_of_items_groups_them_again(cx: &mut TestAppContext) {
        let seeded = seed(3);
        let (handle, view, gallery) = open_grouped(cx, &seeded, ResultGrouping::Stacks);
        let mix = node_at(cx, &view, &seeded.root.join("studio_mix.txt"));
        let layout = |cx: &mut TestAppContext| {
            cx.update_window(handle, |_, w, cx| w.render_frame(cx))
                .unwrap();
            cx.read_entity(&gallery, |g, _| Rc::clone(g.groups.layout().unwrap()))
        };
        let before = layout(cx);
        cx.update_window(handle, |_, w, cx| {
            w.hover(("folder-entry", mix.index()), cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert!(Rc::ptr_eq(&before, &layout(cx)), "a pointer moved");
        cx.update_window(handle, |_, _, cx| {
            let state = view.read(cx).state().clone();
            state.update(cx, |state, cx| state.set_kind(KindFilter::Images, cx));
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(layout(cx).slots.len(), 1, "the notes are filtered out");
    }

    #[gpui_kit::test]
    fn grouped_gallery_stays_grouped_during_folder_rescan(cx: &mut TestAppContext) {
        let seeded = seed(3);
        let (handle, view, gallery) = open_grouped(cx, &seeded, ResultGrouping::Stacks);
        assert_eq!(drawn_slots(cx, handle, &gallery).len(), 3);
        std::fs::write(seeded.root.join("fresh.txt"), "new").unwrap();
        let state = cx.read_entity(&view, |v, _| v.state().clone());
        cx.update(|cx| state.update(cx, AppState::refresh_and_land));
        cx.update_window(handle, |_, w, cx| w.render_frame(cx))
            .unwrap();
        assert!(
            cx.read_entity(&gallery, |g, _| g.groups.found().is_some()),
            "groups stay mounted on the rescan frame"
        );
        cx.run_until_parked();
        assert_eq!(drawn_slots(cx, handle, &gallery).len(), 4);
    }
}

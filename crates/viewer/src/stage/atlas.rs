//! GPU-native 2D Semantic Atlas stage view (`FolderLayout::Atlas`, `STR-71`).
//!
//! Renders every indexed file in the active folder as an interactive, zoomable
//! semantic constellation backed by [`crate::search::atlas`]:
//! - Progressive `PaCMAP` layout + SQLite `atlas_coords` warm-start cache
//! - `QuadTree`-accelerated frustum culling, hover hit-testing, and camera pan/zoom
//! - Semantic level-of-detail transition from modality-encoded vector glyphs to GPU-painted
//!   decoded thumbnails (`window.paint_image`) on zoom-in
//! - Optional live Hover Audio Scrub through the shared [`AudioEngine`]
//! - Live side inspector with nearest-neighbor camera jump and viewer actions

mod canvas;
mod compass;
mod inspector;

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use explorer::{KindFilter, Query};
use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui_kit::assets::IconName as Icons;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::empty::{
    Empty, EmptyContent, EmptyHeader, EmptyMedia, EmptyMediaVariant, EmptyTitle,
};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, AppContext as _, Bounds, Context, Entity, InteractiveElement as _,
    IntoElement, ParentElement as _, Pixels, Point, Render, Role, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, SvgRenderer, Task,
    TestSupportExt as _, Window, div, point, px,
};

use crate::audio::AudioEngine;
use crate::explorer_panel::IndexEvent;
use crate::persist::{SavedSeed, SavedSmartView};
use crate::search::atlas::{AtlasFrame, AtlasLayout, AtlasNode, Point2D, build_or_load_atlas};
use crate::search::{
    MediaKind, ModelProfile, SearchMode, SearchSettings, SeedPolarity, Sensitivity,
};
use crate::stage::Load;
use crate::stage::folder;
use crate::stage::gallery::disk_cache::DiskCache;
use crate::stage::gallery::read::{self as thumb_read, Read as ThumbRead};
use crate::stage::gallery::thumbs::{Reading, Thumbs};
use crate::state::{AppState, FolderLayout, LibraryChange};

use self::compass::{AtlasMode, CompassState};

/// Minimum camera zoom factor.
pub(super) const MIN_ZOOM: f32 = 0.5;
/// Maximum camera zoom factor.
pub(super) const MAX_ZOOM: f32 = 24.0;
/// Zoom level where nodes transition from modality glyphs to GPU-painted thumbnails.
pub(super) const THUMB_DETAIL_ZOOM: f32 = 2.2;
/// Multiplicative step for toolbar and keyboard zoom buttons.
const ZOOM_STEP: f32 = 1.35;
/// In-memory thumbnail budget for Atlas detail tiles and inspector previews (32 MB).
const ATLAS_THUMB_BYTES: usize = 32 * 1024 * 1024;
/// Maximum concurrent background thumbnail decodes pumped per frame.
const MAX_ATLAS_THUMB_LOADS: usize = 6;

/// 2D pan/zoom camera mapping normalized Atlas coordinates (`[-1, 1]^2`) to viewport pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct AtlasCamera {
    pub center: Point2D,
    pub zoom: f32,
}

impl Default for AtlasCamera {
    fn default() -> Self {
        Self {
            center: Point2D::new(0.0, 0.0),
            zoom: 1.0,
        }
    }
}

impl AtlasCamera {
    /// Pixels per world unit for `bounds` at the current zoom.
    pub(super) fn scale_px(self, bounds: Bounds<Pixels>) -> f32 {
        let min_dim = bounds
            .size
            .width
            .as_f32()
            .min(bounds.size.height.as_f32())
            .max(1.0);
        min_dim * 0.44 * self.zoom
    }

    /// Maps an Atlas world point into absolute window pixel coordinates inside `bounds`.
    pub(super) fn world_to_screen(self, pt: Point2D, bounds: Bounds<Pixels>) -> Point<Pixels> {
        let scale = self.scale_px(bounds);
        let mid_x = bounds.origin.x.as_f32() + bounds.size.width.as_f32() * 0.5;
        let mid_y = bounds.origin.y.as_f32() + bounds.size.height.as_f32() * 0.5;
        point(
            px(mid_x + (pt.x - self.center.x) * scale),
            px(mid_y - (pt.y - self.center.y) * scale),
        )
    }

    /// Maps an absolute window pixel coordinate inside `bounds` back into Atlas world space.
    pub(super) fn screen_to_world(self, pt: Point<Pixels>, bounds: Bounds<Pixels>) -> Point2D {
        let scale = self.scale_px(bounds).max(1e-3);
        let mid_x = bounds.origin.x.as_f32() + bounds.size.width.as_f32() * 0.5;
        let mid_y = bounds.origin.y.as_f32() + bounds.size.height.as_f32() * 0.5;
        Point2D::new(
            self.center.x + (pt.x.as_f32() - mid_x) / scale,
            self.center.y - (pt.y.as_f32() - mid_y) / scale,
        )
    }

    /// Visible world-space bounding rectangle covering `bounds` expanded by `pad_px`.
    pub(super) fn visible_world_rect(
        self,
        bounds: Bounds<Pixels>,
        pad_px: f32,
    ) -> (f32, f32, f32, f32) {
        let scale = self.scale_px(bounds).max(1e-3);
        let half_w = (bounds.size.width.as_f32() * 0.5 + pad_px) / scale;
        let half_h = (bounds.size.height.as_f32() * 0.5 + pad_px) / scale;
        (
            self.center.x - half_w,
            self.center.y - half_h,
            self.center.x + half_w,
            self.center.y + half_h,
        )
    }

    /// Zooms by `factor`, keeping the world point under `cursor` stationary on screen.
    pub(super) fn zoom_at(&mut self, factor: f32, cursor: Point<Pixels>, bounds: Bounds<Pixels>) {
        if !factor.is_finite() || factor <= 0.0 {
            return;
        }
        let next_zoom = (self.zoom * factor).clamp(MIN_ZOOM, MAX_ZOOM);
        if (next_zoom - self.zoom).abs() < 1e-4 {
            return;
        }
        let anchor_before = self.screen_to_world(cursor, bounds);
        self.zoom = next_zoom;
        let anchor_after = self.screen_to_world(cursor, bounds);
        self.center.x += anchor_before.x - anchor_after.x;
        self.center.y += anchor_before.y - anchor_after.y;
    }

    /// Pans the camera by a screen-space pixel delta (`event.position - last`).
    pub(super) fn pan_by(&mut self, delta: Point<Pixels>, bounds: Bounds<Pixels>) {
        let scale = self.scale_px(bounds).max(1e-3);
        self.center.x -= delta.x.as_f32() / scale;
        self.center.y += delta.y.as_f32() / scale;
    }

    /// Centers the camera on `pt`, zooming in to at least `min_zoom` if currently further out.
    pub(super) fn focus_world(&mut self, pt: Point2D, min_zoom: f32) {
        self.center = pt;
        self.zoom = self.zoom.max(min_zoom).clamp(MIN_ZOOM, MAX_ZOOM);
    }

    /// Resets camera to fit the entire normalized `[-1, 1]^2` Atlas.
    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AtlasKey {
    scope: PathBuf,
    roots: Vec<PathBuf>,
    profile: ModelProfile,
    index_rev: u64,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct DragState {
    pub start: Point<Pixels>,
    pub last: Point<Pixels>,
    pub moved: bool,
}

/// Active pointer interaction tool on the Semantic Atlas canvas (`STR-73`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum AtlasTool {
    /// Drag to pan camera, click to inspect, double-click to open.
    #[default]
    Pan,
    /// Freehand lasso drag to select an arbitrary cluster of files.
    Lasso,
}

enum AtlasMessage {
    Progress(AtlasFrame),
    Ready(Box<AtlasLayout>),
}

/// Interactive GPU-native 2D Semantic Atlas view for the active folder.
pub(crate) struct AtlasView {
    pub(super) state: Entity<AppState>,
    pub(super) search_store: Option<PathBuf>,
    pub(super) search_settings: SearchSettings,
    pub(super) audio_engine: AudioEngine,
    pub(super) thumbs: Thumbs,
    disk_cache: Option<Arc<DiskCache>>,
    thumb_loads: HashMap<Arc<Path>, Load>,
    svg: SvgRenderer,
    pub(super) scope: Option<PathBuf>,
    roots: Vec<PathBuf>,
    index_rev: u64,
    loaded_key: Option<AtlasKey>,
    pub(super) loading: bool,
    pub(super) progress: Option<(usize, usize)>,
    pub(super) layout: AtlasLayout,
    pub(super) camera: AtlasCamera,
    compass: CompassState,
    pub(super) last_bounds: Rc<Cell<Bounds<Pixels>>>,
    pub(super) hovered: Option<usize>,
    pub(super) selected: Option<usize>,
    pub(super) drag: Option<DragState>,
    pub(super) tool: AtlasTool,
    pub(super) show_bridges: bool,
    pub(super) lasso_draft: Vec<Point2D>,
    pub(super) lasso_selected: HashSet<usize>,
    pub(super) hover_audition: bool,
    pub(super) audition_path: Option<Arc<Path>>,
    audition_task: Option<Task<()>>,
    cancel: Arc<AtomicBool>,
    gen_id: u64,
    load_task: Option<Task<()>>,
    stream_task: Option<Task<()>>,
    _subscriptions: [Subscription; 2],
}

impl std::fmt::Debug for AtlasView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AtlasView")
            .field("scope", &self.scope)
            .field("nodes", &self.layout.nodes.len())
            .field("loading", &self.loading)
            .field("camera", &self.camera)
            .finish_non_exhaustive()
    }
}

impl Drop for AtlasView {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.stop_audition();
        self.stop_thumbs();
    }
}

impl AtlasView {
    pub(crate) fn new(
        state: Entity<AppState>,
        session: &crate::Session,
        disk_cache: Option<Arc<DiskCache>>,
        audio_engine: AudioEngine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let observe = cx.observe(&state, |this, _, cx| this.sync(cx));
        let library = cx.subscribe(&state, |this, _, _: &LibraryChange, cx| {
            this.invalidate_index(cx);
        });
        cx.on_release(|this, cx| {
            this.stop_audition();
            this.stop_thumbs();
            for image in this.thumbs.drain() {
                cx.drop_image(image, None);
            }
        })
        .detach();
        let search_store = session.search_dir.clone();
        let profile =
            crate::search::resolve_profile(search_store.as_deref(), session.model_profile);
        let search_settings = SearchSettings {
            profile,
            compute: session.compute_mode,
            media_enabled: session.media_indexing.is_enabled(),
            vision_detail: session.vision_detail,
        };
        let compass = CompassState::new(window, cx);
        let svg = cx.svg_renderer();
        let mut this = Self {
            state,
            search_store,
            search_settings,
            audio_engine,
            thumbs: Thumbs::with_budget(ATLAS_THUMB_BYTES),
            disk_cache,
            thumb_loads: HashMap::new(),
            svg,
            scope: None,
            roots: Vec::new(),
            index_rev: 0,
            loaded_key: None,
            loading: false,
            progress: None,
            layout: AtlasLayout::default(),
            camera: AtlasCamera::default(),
            compass,
            last_bounds: Rc::new(Cell::new(Bounds::default())),
            hovered: None,
            selected: None,
            drag: None,
            tool: AtlasTool::default(),
            show_bridges: false,
            lasso_draft: Vec::new(),
            lasso_selected: HashSet::new(),
            hover_audition: false,
            audition_path: None,
            audition_task: None,
            cancel: Arc::new(AtomicBool::new(false)),
            gen_id: 0,
            load_task: None,
            stream_task: None,
            _subscriptions: [observe, library],
        };
        this.sync(cx);
        this
    }

    /// Whether any Concept Compass text input inside the Atlas currently holds focus.
    pub(crate) fn contains_focused(&self, window: &Window, cx: &App) -> bool {
        self.compass.contains_focused(window, cx)
    }

    /// Synchronizes scope and triggers progressive Atlas layout when active.
    pub(crate) fn sync(&mut self, cx: &mut Context<Self>) {
        let (is_atlas, scope, roots) = {
            let state = self.state.read(cx);
            let active = state.stage_view() == crate::StageView::Folder
                && !state.is_presenting()
                && state.folder_layout() == FolderLayout::Atlas;
            let scope = if active {
                state
                    .explorer()
                    .zip(state.current())
                    .filter(|(e, id)| e.tree().kind(*id).is_folder())
                    .map(|(e, id)| e.tree().abs_path(id))
            } else {
                None
            };
            (active, scope, state.root_folders())
        };
        if !is_atlas {
            return;
        }
        let scope_changed = self.scope != scope;
        if scope_changed {
            self.scope.clone_from(&scope);
            self.hovered = None;
            self.selected = None;
            self.drag = None;
            self.lasso_draft.clear();
            self.lasso_selected.clear();
            self.camera.reset();
            self.compass.clear_for_new_scope();
            self.stop_audition();
        }
        self.roots = roots;
        self.ensure_loaded(cx);
        cx.notify();
    }

    /// Releases active audio audition and cancels background tasks when leaving Atlas.
    pub(crate) fn on_hidden(&mut self, cx: &mut Context<Self>) {
        self.stop_audition();
        self.stop_thumbs();
        self.compass.cancel_task();
        self.cancel.store(true, Ordering::Relaxed);
        self.load_task = None;
        self.stream_task = None;
        self.drag = None;
        self.lasso_draft.clear();
        self.hovered = None;
        if self.loading {
            self.loading = false;
            self.loaded_key = None;
        }
        cx.notify();
    }

    /// Reacts to background index updates and profile changes.
    pub(crate) fn handle_index_event(&mut self, event: &IndexEvent, cx: &mut Context<Self>) {
        match event {
            IndexEvent::ModelState { settings, .. } => {
                if self.search_settings != *settings {
                    let profile_changed = self.search_settings.profile != settings.profile;
                    self.search_settings = *settings;
                    if profile_changed {
                        self.compass.invalidate_phrase_cache();
                        self.invalidate_index(cx);
                    }
                }
            }
            IndexEvent::Committed(entries) if !entries.is_empty() => {
                self.invalidate_index(cx);
            }
            IndexEvent::Reconciled(_) => {
                self.invalidate_index(cx);
            }
            _ => {}
        }
    }

    fn invalidate_index(&mut self, cx: &mut Context<Self>) {
        self.index_rev = self.index_rev.wrapping_add(1);
        self.loaded_key = None;
        self.sync(cx);
    }

    /// Zooms in around the viewport center.
    pub(crate) fn zoom_in(&mut self, cx: &mut Context<Self>) {
        let bounds = self.last_bounds.get();
        self.camera.zoom_at(ZOOM_STEP, bounds.center(), bounds);
        cx.notify();
    }

    /// Zooms out around the viewport center.
    pub(crate) fn zoom_out(&mut self, cx: &mut Context<Self>) {
        let bounds = self.last_bounds.get();
        self.camera
            .zoom_at(1.0 / ZOOM_STEP, bounds.center(), bounds);
        cx.notify();
    }

    /// Fits the entire Semantic Atlas into the viewport.
    pub(crate) fn zoom_reset(&mut self, cx: &mut Context<Self>) {
        self.camera.reset();
        cx.notify();
    }

    /// Toggles automatic audio audition while hovering audio nodes.
    pub(super) fn toggle_hover_audition(&mut self, cx: &mut Context<Self>) {
        self.hover_audition = !self.hover_audition;
        if !self.hover_audition {
            self.stop_audition();
        } else if let Some(idx) = self.hovered
            && let Some(node) = self.layout.nodes.get(idx)
            && node.kind == MediaKind::Audio
        {
            let path: Arc<Path> = node.path.as_path().into();
            self.start_hover_audition(path, cx);
        }
        cx.notify();
    }

    /// Switches between Pan and Lasso pointer interaction modes.
    pub(super) fn set_tool(&mut self, tool: AtlasTool, cx: &mut Context<Self>) {
        if self.tool != tool {
            self.tool = tool;
            self.drag = None;
            self.lasso_draft.clear();
            cx.notify();
        }
    }

    /// Toggles the curved Cross-Modal Bridges overlay.
    pub(super) fn toggle_bridges(&mut self, cx: &mut Context<Self>) {
        self.show_bridges = !self.show_bridges;
        cx.notify();
    }

    /// Selects every active-filter-matching node enclosed by world-space `polygon`.
    pub(super) fn apply_lasso_polygon(&mut self, polygon: &[Point2D], cx: &mut Context<Self>) {
        let hits = self.layout.quadtree.query_polygon(polygon);
        self.lasso_selected = hits
            .into_iter()
            .filter(|&idx| {
                self.layout
                    .nodes
                    .get(idx)
                    .is_some_and(|node| self.matches_active_filter(node, cx))
            })
            .collect();
        cx.notify();
    }

    /// Clears any active lasso selection.
    pub(super) fn clear_lasso(&mut self, cx: &mut Context<Self>) {
        if !self.lasso_selected.is_empty() || !self.lasso_draft.is_empty() {
            self.lasso_selected.clear();
            self.lasso_draft.clear();
            cx.notify();
        }
    }

    /// Sends all lassoed files directly into Checked Gallery for rapid review / presentation.
    pub(super) fn open_lasso_in_gallery(&mut self, cx: &mut Context<Self>) {
        let mut indices: Vec<usize> = self.lasso_selected.iter().copied().collect();
        indices.sort_unstable();
        let paths: Vec<PathBuf> = indices
            .into_iter()
            .filter_map(|idx| self.layout.nodes.get(idx).map(|n| n.path.clone()))
            .collect();
        if paths.is_empty() {
            return;
        }
        self.stop_audition();
        self.state
            .update(cx, |s, cx| s.open_lasso_gallery(&paths, cx));
    }

    /// Pins up to 4 exemplar files nearest the lasso centroid as a sidebar Smart View.
    #[expect(
        clippy::cast_precision_loss,
        reason = "small lasso selection count converts to f32 cleanly for centroid mean"
    )]
    pub(super) fn pin_lasso_as_smart_view(&mut self, cx: &mut Context<Self>) {
        let indices: Vec<usize> = self
            .lasso_selected
            .iter()
            .copied()
            .filter(|&idx| idx < self.layout.nodes.len())
            .collect();
        if indices.is_empty() {
            return;
        }
        let inv = 1.0 / (indices.len() as f32);
        let mean_x = indices
            .iter()
            .map(|&i| self.layout.nodes[i].pos.x)
            .sum::<f32>()
            * inv;
        let mean_y = indices
            .iter()
            .map(|&i| self.layout.nodes[i].pos.y)
            .sum::<f32>()
            * inv;
        let center = Point2D::new(mean_x, mean_y);

        let mut ranked = indices.clone();
        ranked.sort_by(|&a, &b| {
            self.layout.nodes[a]
                .pos
                .dist_sq(center)
                .total_cmp(&self.layout.nodes[b].pos.dist_sq(center))
                .then_with(|| a.cmp(&b))
        });

        let seeds: Vec<SavedSeed> = ranked
            .into_iter()
            .take(4)
            .map(|idx| SavedSeed {
                path: self.layout.nodes[idx].path.clone(),
                polarity: SeedPolarity::Positive,
            })
            .collect();

        let mut cluster_counts: HashMap<usize, usize> = HashMap::new();
        for &idx in &indices {
            *cluster_counts
                .entry(self.layout.nodes[idx].cluster_id)
                .or_default() += 1;
        }
        let dominant_cluster = cluster_counts
            .into_iter()
            .max_by_key(|&(_, count)| count)
            .and_then(|(cid, _)| self.layout.clusters.iter().find(|c| c.id == cid))
            .map(|c| c.label.clone());
        let name = dominant_cluster.unwrap_or_else(|| format!("Atlas ({})", indices.len()));

        let view = SavedSmartView {
            id: String::new(),
            name,
            query: String::new(),
            seeds,
            kind: KindFilter::All,
            scope: self.scope.clone(),
            mode: SearchMode::Semantic,
            sensitivity: Sensitivity::default(),
        };
        self.state.update(cx, |s, cx| s.pin_smart_view(view, cx));
        cx.notify();
    }

    /// Selects `idx` and optionally centers the camera on it.
    pub(super) fn select_node(
        &mut self,
        idx: Option<usize>,
        focus_camera: bool,
        cx: &mut Context<Self>,
    ) {
        self.selected = idx;
        if focus_camera
            && let Some(i) = idx
            && let Some(node) = self.layout.nodes.get(i)
        {
            self.camera.focus_world(node.pos, THUMB_DETAIL_ZOOM);
        }
        cx.notify();
    }

    /// Opens the file at `idx` in the Stage file viewer.
    pub(super) fn open_node(&mut self, idx: usize, cx: &mut Context<Self>) {
        let Some(path) = self.layout.nodes.get(idx).map(|n| n.path.clone()) else {
            return;
        };
        self.stop_audition();
        self.state.update(cx, |s, cx| {
            s.open_search_hit(&path, None, None, None, false, cx);
        });
    }

    /// Opens cross-modal Find Similar seeded with the file at `idx`.
    pub(super) fn find_similar_node(&mut self, idx: usize, cx: &mut Context<Self>) {
        let Some(path) = self.layout.nodes.get(idx).map(|n| n.path.clone()) else {
            return;
        };
        self.stop_audition();
        self.state.update(cx, |s, cx| s.find_similar(path, cx));
    }

    /// Updates hovered node and drives hover audio scrub when enabled.
    pub(super) fn set_hovered(&mut self, next: Option<usize>, cx: &mut Context<Self>) {
        if self.hovered == next {
            return;
        }
        self.hovered = next;
        if self.hover_audition {
            match next.and_then(|idx| self.layout.nodes.get(idx)) {
                Some(node) if node.kind == MediaKind::Audio => {
                    let path: Arc<Path> = node.path.as_path().into();
                    self.start_hover_audition(path, cx);
                }
                _ => self.stop_audition(),
            }
        }
        cx.notify();
    }

    /// Returns the node index currently displayed in the side inspector.
    pub(super) fn active_inspector_index(&self) -> Option<usize> {
        self.hovered
            .or(self.selected)
            .filter(|&idx| idx < self.layout.nodes.len())
    }

    /// Whether `node` matches the active sidebar kind and filename query filters.
    pub(super) fn matches_active_filter(&self, node: &AtlasNode, cx: &App) -> bool {
        let state = self.state.read(cx);
        let kind_filter: KindFilter = state.kind();
        if !node.kind.matches_filter(kind_filter) {
            return false;
        }
        let query_str = state.query();
        if query_str.is_empty() {
            return true;
        }
        let parsed = Query::parse(query_str);
        let name = node
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        parsed.matches(name)
    }

    pub(super) fn stop_audition(&mut self) {
        self.audition_task = None;
        if let Some(path) = self.audition_path.take()
            && self.audio_engine.is_playing_path(&path)
        {
            self.audio_engine.stop();
        }
    }

    pub(super) fn toggle_audition_path(&mut self, path: Arc<Path>, cx: &mut Context<Self>) {
        if self.audio_engine.is_playing_path(&path) {
            self.stop_audition();
            cx.notify();
            return;
        }
        self.start_hover_audition(path, cx);
    }

    fn start_hover_audition(&mut self, path: Arc<Path>, cx: &mut Context<Self>) {
        if self.audition_path.as_deref() == Some(path.as_ref())
            && self.audio_engine.is_playing_path(&path)
        {
            return;
        }
        self.stop_audition();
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
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(80))
                    .await;
                if !engine.is_playing_path(&path) {
                    drop(this.update(cx, |view, cx| {
                        view.audition_task = None;
                        if view.audition_path.as_deref() == Some(path.as_ref()) {
                            view.audition_path = None;
                        }
                        cx.notify();
                    }));
                    break;
                }
            }
        }));
    }

    fn stop_thumbs(&mut self) {
        for load in self.thumb_loads.values() {
            load.stop.store(true, Ordering::Relaxed);
        }
        self.thumb_loads.clear();
    }

    fn ensure_loaded(&mut self, cx: &mut Context<Self>) {
        let Some(store) = self.search_store.clone() else {
            self.layout = AtlasLayout::default();
            self.loading = false;
            return;
        };
        let Some(scope) = self.scope.clone() else {
            return;
        };
        let key = AtlasKey {
            scope: scope.clone(),
            roots: self.roots.clone(),
            profile: self.search_settings.profile,
            index_rev: self.index_rev,
        };
        if self.loaded_key.as_ref() == Some(&key) {
            return;
        }

        self.cancel.store(true, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Arc::clone(&cancel);
        self.gen_id = self.gen_id.wrapping_add(1);
        let gen_id = self.gen_id;
        self.loaded_key = Some(key);
        self.loading = true;
        self.progress = None;

        let profile = self.search_settings.profile;
        let roots = self.roots.clone();
        let (tx, mut rx) = mpsc::unbounded::<AtlasMessage>();

        self.load_task = Some(cx.background_spawn(async move {
            let progress_tx = tx.clone();
            let result =
                build_or_load_atlas(&store, profile, &roots, &scope, &cancel, move |frame| {
                    let _sent = progress_tx.unbounded_send(AtlasMessage::Progress(frame));
                });
            if !cancel.load(Ordering::Relaxed) {
                let layout = result.unwrap_or_default();
                let _sent = tx.unbounded_send(AtlasMessage::Ready(Box::new(layout)));
            }
        }));

        self.stream_task = Some(cx.spawn(async move |this, cx| {
            while let Some(msg) = rx.next().await {
                let keep_going = this.update(cx, |view, cx| {
                    if view.gen_id != gen_id {
                        return false;
                    }
                    match msg {
                        AtlasMessage::Progress(frame) => {
                            view.progress = Some((frame.step, frame.total_steps));
                            if view.compass.mode == AtlasMode::Atlas
                                && view.layout.nodes.len() == frame.positions.len()
                                && !frame.positions.is_empty()
                            {
                                view.install_positions(&frame.positions);
                            }
                            cx.notify();
                            true
                        }
                        AtlasMessage::Ready(layout) => {
                            let atlas_pos: Vec<Point2D> =
                                layout.nodes.iter().map(|n| n.pos).collect();
                            view.compass.atlas_positions = atlas_pos;
                            view.compass.compass_positions.clear();
                            view.layout = *layout;
                            view.loading = false;
                            view.progress = None;
                            if view.selected.is_some_and(|i| i >= view.layout.nodes.len()) {
                                view.selected = None;
                            }
                            if view.hovered.is_some_and(|i| i >= view.layout.nodes.len()) {
                                view.hovered = None;
                            }
                            view.lasso_selected.retain(|&i| i < view.layout.nodes.len());
                            if view.compass.mode == AtlasMode::Compass {
                                view.apply_compass_projection(cx);
                            }
                            cx.notify();
                            false
                        }
                    }
                });
                if !matches!(keep_going, Ok(true)) {
                    break;
                }
            }
        }));
    }

    /// Schedules background thumbnail decodes for the inspector and zoomed-in visible tiles.
    pub(super) fn pump_thumbnails(&mut self, window: &Window, cx: &mut Context<Self>) {
        if let Some(idx) = self.active_inspector_index()
            && let Some(path) = self.layout.nodes.get(idx).map(|n| n.path.clone())
        {
            self.pump_thumb(&path, 280, window, cx);
        }
        if self.camera.zoom < THUMB_DETAIL_ZOOM || self.layout.nodes.is_empty() {
            return;
        }
        let bounds = self.last_bounds.get();
        if bounds.size.width <= px(1.) || bounds.size.height <= px(1.) {
            return;
        }
        let (min_x, min_y, max_x, max_y) = self.camera.visible_world_rect(bounds, 48.0);
        let mut visible = Vec::new();
        self.layout
            .quadtree
            .query_rect(min_x, min_y, max_x, max_y, &mut visible);
        let center = self.camera.center;
        visible.sort_by(|&a, &b| {
            let da = self.layout.nodes[a].pos.dist_sq(center);
            let db = self.layout.nodes[b].pos.dist_sq(center);
            da.total_cmp(&db)
        });
        for idx in visible {
            if self.thumb_loads.len() >= MAX_ATLAS_THUMB_LOADS {
                break;
            }
            let node = &self.layout.nodes[idx];
            if matches!(node.kind, MediaKind::Text) {
                continue;
            }
            let path = node.path.clone();
            self.pump_thumb(&path, 128, window, cx);
        }
    }

    fn pump_thumb(&mut self, path: &Path, target_px: u32, window: &Window, cx: &mut Context<Self>) {
        if !path.is_absolute() || self.thumb_loads.len() >= MAX_ATLAS_THUMB_LOADS {
            return;
        }
        let path_arc: Arc<Path> = path.into();
        if self.thumb_loads.contains_key(&path_arc) {
            return;
        }
        let scale = window.scale_factor().max(1.0);
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss,
            reason = "small positive thumbnail dimension scaled to device pixels"
        )]
        let fit_dim = ((target_px as f32) * scale).ceil() as u32;
        let fit = (fit_dim, fit_dim);
        let tree_gen = self.state.read(cx).staged().0;
        let Some(Reading { held }) = self.thumbs.wants(&path_arc, tree_gen, fit) else {
            return;
        };
        let name = file_name(path);
        let svg = self.svg.clone();
        let disk_cache = self.disk_cache.clone();
        let (key, read_path) = (Arc::clone(&path_arc), Arc::clone(&path_arc));
        let stop = Arc::new(AtomicBool::new(false));
        let read_stop = Arc::clone(&stop);
        let task = cx.spawn_in(window, async move |this, cx| {
            let read = cx
                .background_spawn(async move {
                    thumb_read::read(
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
            drop(this.update(cx, |view, cx| {
                view.thumb_loads.remove(&key);
                if matches!(read, ThumbRead::Stopped) {
                    return;
                }
                let evicted = view.thumbs.insert(key, read, fit, tree_gen);
                for image in evicted {
                    cx.drop_image(image, None);
                }
                cx.notify();
            }));
            Ok(())
        });
        self.thumb_loads
            .insert(path_arc, Load { _task: task, stop });
    }

    fn toolbar_count_text(&self, cx: &App) -> String {
        let total = self.layout.nodes.len();
        if self.loading && total == 0 {
            return "Building Atlas…".into();
        }
        if total == 0 {
            return "0 indexed".into();
        }
        let matching = self
            .layout
            .nodes
            .iter()
            .filter(|node| self.matches_active_filter(node, cx))
            .count();
        if let Some((step, max_steps)) = self.progress
            && max_steps > 0
        {
            return format!("{total} indexed · {step}/{max_steps}");
        }
        if matching != total {
            format!("{matching} of {total} indexed")
        } else if self.layout.clusters.len() > 1 {
            format!("{total} indexed · {} topics", self.layout.clusters.len())
        } else {
            format!("{total} indexed")
        }
    }

    fn render_toolbar(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let state = self.state.read(cx);
        let total = state
            .explorer()
            .zip(state.current())
            .map_or(0, |(e, id)| e.children(id).len());
        let filtered = state
            .explorer()
            .is_some_and(explorer::Explorer::is_filter_active);
        let toolbar = folder::Toolbar {
            sort: state.sort(),
            crop: state.tile_crop(),
            count: total,
            count_override: Some(self.toolbar_count_text(cx)),
            folder: Some(folder::FolderToolbar {
                layout: FolderLayout::Atlas,
                total,
                filtered,
            }),
            state: self.state.clone(),
            density: None,
            grouping: None,
        };
        folder::toolbar(toolbar, cx)
    }
}

impl Render for AtlasView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.pump_thumbnails(window, cx);
        let theme = cx.theme();
        let body: AnyElement = if self.loading && self.layout.nodes.is_empty() {
            render_loading(self.progress, cx)
        } else if self.layout.nodes.is_empty() {
            render_empty(cx)
        } else {
            let canvas = self.render_canvas(window, cx);
            let inspector = self
                .active_inspector_index()
                .map(|idx| self.render_inspector(idx, cx));
            v_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .child(self.render_subbar(cx))
                .child(
                    h_flex()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .child(canvas)
                        .children(inspector),
                )
                .into_any_element()
        };

        v_flex()
            .id("folder-atlas")
            .test_support()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(self.render_toolbar(cx))
            .child(body)
    }
}

fn render_loading(progress: Option<(usize, usize)>, cx: &App) -> AnyElement {
    let label: SharedString = match progress {
        Some((step, total)) if total > 0 => {
            format!("Refining Semantic Atlas ({step}/{total})…").into()
        }
        _ => "Building Semantic Atlas…".into(),
    };
    v_flex()
        .id("atlas-loading")
        .test_support()
        .role(Role::Status)
        .aria_label(label.clone())
        .flex_1()
        .size_full()
        .items_center()
        .justify_center()
        .gap_3()
        .child(Spinner::new().small())
        .child(
            div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(label),
        )
        .into_any_element()
}

fn render_empty(cx: &App) -> AnyElement {
    let theme = cx.theme();
    div()
        .id("atlas-empty")
        .test_support()
        .flex_1()
        .size_full()
        .flex()
        .child(
            Empty::new()
                .header(
                    EmptyHeader::new()
                        .media(
                            EmptyMedia::new()
                                .with_variant(EmptyMediaVariant::Icon)
                                .child(
                                    Icon::new(Icons::Orbit)
                                        .size_4()
                                        .text_color(theme.muted_foreground),
                                ),
                        )
                        .title(EmptyTitle::new().child("No indexed files in this folder")),
                )
                .content(
                    EmptyContent::new().child(
                        Button::new("atlas-open-indexing")
                            .primary()
                            .small()
                            .icon(Icons::Sparkles)
                            .label("Index Folder…")
                            .on_click(|_, window, cx| {
                                window.dispatch_action(
                                    Box::new(crate::keys::ManageContentSearch),
                                    cx,
                                );
                            }),
                    ),
                ),
        )
        .into_any_element()
}

pub(super) fn file_name(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .map_or_else(|| path.display().to_string(), str::to_owned)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AppContext as _, Bounds, TestAppContext, point, px, size};

    use super::{AtlasCamera, MAX_ZOOM, MIN_ZOOM};
    use crate::search::atlas::Point2D;
    use crate::search::backend::WIDTH;
    use crate::{AppView, FolderLayout, Launch, Session, StageView};

    fn axis_vec(axis: usize, sub: usize, eps: f32) -> Vec<f32> {
        let mut v = vec![0.0_f32; WIDTH];
        v[axis] = 1.0;
        v[sub] = eps;
        let norm = v.iter().map(|&x| x * x).sum::<f32>().sqrt();
        for x in &mut v {
            *x /= norm;
        }
        v
    }

    #[test]
    fn camera_round_trips_world_screen_and_anchors_zoom_at_cursor() {
        let bounds = Bounds::new(point(px(40.), px(20.)), size(px(800.), px(600.)));
        let mut cam = AtlasCamera::default();
        let world = Point2D::new(0.45, -0.32);
        let screen = cam.world_to_screen(world, bounds);
        let back = cam.screen_to_world(screen, bounds);
        assert!((back.x - world.x).abs() < 1e-4);
        assert!((back.y - world.y).abs() < 1e-4);

        let cursor = point(px(620.), px(210.));
        let anchor_before = cam.screen_to_world(cursor, bounds);
        cam.zoom_at(2.5, cursor, bounds);
        let anchor_after = cam.screen_to_world(cursor, bounds);
        assert!(
            (anchor_before.x - anchor_after.x).abs() < 1e-4
                && (anchor_before.y - anchor_after.y).abs() < 1e-4,
            "world point under cursor remains stationary during zoom"
        );

        cam.zoom_at(1000.0, cursor, bounds);
        assert!((cam.zoom - MAX_ZOOM).abs() < 1e-4);
        cam.zoom_at(0.0001, cursor, bounds);
        assert!((cam.zoom - MIN_ZOOM).abs() < 1e-4);
    }

    fn setup_seeded_atlas_window(
        cx: &mut TestAppContext,
        initial_layout: FolderLayout,
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        gpui_kit::Entity<AppView>,
        gpui_kit::AnyWindowHandle,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let store = tempfile::tempdir().unwrap();

        let ocean_a = root.join("ocean_dawn.txt");
        let ocean_b = root.join("ocean_tide.txt");
        let synth_a = root.join("synth_pad.txt");
        let synth_b = root.join("synth_lead.txt");
        fs::write(&ocean_a, b"calm sea waves at dawn").unwrap();
        fs::write(&ocean_b, b"rising ocean tide").unwrap();
        fs::write(&synth_a, b"warm analog synth pad").unwrap();
        fs::write(&synth_b, b"bright modular synth lead").unwrap();

        crate::search::seed_vectors_for_test(
            store.path(),
            &root,
            &[
                (&ocean_a, axis_vec(0, 10, 0.05), Vec::new()),
                (&ocean_b, axis_vec(0, 11, 0.06), Vec::new()),
                (&synth_a, axis_vec(1, 20, 0.05), Vec::new()),
                (&synth_b, axis_vec(1, 21, 0.06), Vec::new()),
            ],
        )
        .unwrap();

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
        });
        let session = Session {
            search_dir: Some(store.path().to_owned()),
            folder_layout: initial_layout,
            ..Session::default()
        };
        let window_handle = cx.add_window(|window, cx| {
            window.resize(size(px(1100.), px(720.)));
            AppView::with_session(Launch::Folders(vec![root]), session, window, cx)
        });
        cx.run_until_parked();
        let view = window_handle.root(cx).unwrap();
        (dir, store, view, *window_handle)
    }

    #[gpui_kit::test]
    fn folder_atlas_canvas_inspector_zoom_and_open_file(cx: &mut TestAppContext) {
        let (_dir, _store, view, handle) = setup_seeded_atlas_window(cx, FolderLayout::Gallery);

        // Open the folder in the stage, then switch to Folder Layout #4 (Semantic Atlas).
        let root_row = cx.read_entity(&view, |v, cx| {
            v.state().read(cx).explorer().unwrap().rows()[0].index()
        });
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.click(("row", root_row), cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.click("folder-atlas-view", cx);
        })
        .unwrap();
        cx.run_until_parked();

        assert_eq!(
            cx.read_entity(&view, |v, cx| v.state().read(cx).folder_layout()),
            FolderLayout::Atlas
        );

        // Verify GPU Atlas canvas and HUD zoom + hover audition controls render and respond.
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.find("folder-atlas").visible());
            assert!(w.find("atlas-canvas").visible());
            assert_eq!(w.find("atlas-zoom-label").label(), Some("100%"));
            w.click("atlas-zoom-in", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert_ne!(w.find("atlas-zoom-label").label(), Some("100%"));
            w.click("atlas-fit", cx);
            w.click("atlas-hover-audition", cx);
        })
        .unwrap();
        cx.run_until_parked();

        // Click node 0 on the canvas to open the live side inspector, jump to neighbor, then Open.
        let node0_local = cx.read_entity(&view, |v, cx| {
            let atlas = v.stage().read(cx).atlas().read(cx);
            assert_eq!(atlas.layout.nodes.len(), 4);
            let bounds = atlas.last_bounds.get();
            let screen = atlas
                .camera
                .world_to_screen(atlas.layout.nodes[0].pos, bounds);
            screen - bounds.origin
        });
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.click_at("atlas-canvas", node0_local, cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.find("atlas-inspector").visible());
            assert!(w.find(("atlas-neighbor", 0usize)).visible());
            // Clicking nearest neighbor centers camera & enters detail zoom.
            w.click(("atlas-neighbor", 0usize), cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.find("atlas-inspector-open").visible());
            w.click("atlas-inspector-open", cx);
        })
        .unwrap();
        cx.run_until_parked();

        assert_eq!(
            cx.read_entity(&view, |v, cx| v.state().read(cx).stage_view()),
            StageView::FolderFile
        );
    }

    #[gpui_kit::test]
    fn atlas_concept_compass_custom_axes_file_pins_and_mode_toggle(cx: &mut TestAppContext) {
        let (_dir, _store, view, handle) = setup_seeded_atlas_window(cx, FolderLayout::Atlas);
        let root_row = cx.read_entity(&view, |v, cx| {
            v.state().read(cx).explorer().unwrap().rows()[0].index()
        });
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.click(("row", root_row), cx);
        })
        .unwrap();
        cx.run_until_parked();

        // Capture initial PaCMAP positions before switching to Concept Compass.
        let pacmap_positions: Vec<Point2D> = cx.read_entity(&view, |v, cx| {
            v.stage()
                .read(cx)
                .atlas()
                .read(cx)
                .layout
                .nodes
                .iter()
                .map(|n| n.pos)
                .collect()
        });
        assert_eq!(pacmap_positions.len(), 4);

        // Switch to Compass mode and enter custom opposing poles matching our seeded files.
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.click("atlas-mode-compass", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.find("compass-controls").visible());
            assert!(w.find("compass-pole-x-neg").visible());
            assert!(w.find("compass-pole-x-pos").visible());
            assert!(w.find("compass-pole-y-neg").visible());
            assert!(w.find("compass-pole-y-pos").visible());
            let atlas = view.read(cx).stage().read(cx).atlas().clone();
            let inputs = atlas.read(cx).compass.inputs.clone();
            for (input, text) in inputs.iter().zip(["ocean", "synth", "dawn", "lead"]) {
                input.update(cx, |state, cx| state.set_value(text, w, cx));
            }
            w.click("compass-apply", cx);
        })
        .unwrap();
        cx.run_until_parked();

        // Verify projected coordinates separate ocean (X-) from synth (X+) and dawn (Y-) from lead (Y+).
        cx.read_entity(&view, |v, cx| {
            let atlas = v.stage().read(cx).atlas().read(cx);
            let pos_of = |suffix: &str| {
                atlas
                    .layout
                    .nodes
                    .iter()
                    .find(|n| n.path.to_string_lossy().ends_with(suffix))
                    .unwrap()
                    .pos
            };
            assert!(
                pos_of("ocean_dawn.txt").x < -0.5,
                "ocean lands on negative X"
            );
            assert!(
                pos_of("synth_lead.txt").x > 0.5,
                "synth lands on positive X"
            );
            assert!(
                pos_of("ocean_dawn.txt").y < pos_of("synth_lead.txt").y,
                "dawn sits below lead along Y axis"
            );
        });

        // Verify edge pole pills reflect the active custom poles, then switch back to Atlas.
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert_eq!(w.find("compass-pole-x-neg").label(), Some("← ocean"));
            assert_eq!(w.find("compass-pole-x-pos").label(), Some("synth →"));
            w.click("atlas-mode-atlas", cx);
        })
        .unwrap();
        cx.run_until_parked();

        let restored: Vec<Point2D> = cx.read_entity(&view, |v, cx| {
            v.stage()
                .read(cx)
                .atlas()
                .read(cx)
                .layout
                .nodes
                .iter()
                .map(|n| n.pos)
                .collect()
        });
        assert_eq!(
            restored, pacmap_positions,
            "Atlas restores exact PaCMAP positions"
        );
    }

    fn setup_cross_modal_atlas_window(
        cx: &mut TestAppContext,
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        gpui_kit::Entity<AppView>,
        gpui_kit::AnyWindowHandle,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let store = tempfile::tempdir().unwrap();

        let wave_img = root.join("ocean_wave.png");
        let wave_wav = root.join("ocean_wave.wav");
        let notes_a = root.join("code_notes.txt");
        let notes_b = root.join("code_spec.txt");
        fs::write(&wave_img, b"png").unwrap();
        fs::write(&wave_wav, b"wav").unwrap();
        fs::write(&notes_a, b"rust architecture").unwrap();
        fs::write(&notes_b, b"memory model").unwrap();

        crate::search::seed_vectors_for_test(
            store.path(),
            &root,
            &[
                (&wave_img, axis_vec(0, 10, 0.04), Vec::new()),
                (&wave_wav, axis_vec(0, 11, 0.05), Vec::new()),
                (&notes_a, axis_vec(1, 20, 0.04), Vec::new()),
                (&notes_b, axis_vec(1, 21, 0.05), Vec::new()),
            ],
        )
        .unwrap();

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
        });
        let session = Session {
            search_dir: Some(store.path().to_owned()),
            folder_layout: FolderLayout::Atlas,
            ..Session::default()
        };
        let window_handle = cx.add_window(|window, cx| {
            window.resize(size(px(1100.), px(720.)));
            AppView::with_session(Launch::Folders(vec![root]), session, window, cx)
        });
        cx.run_until_parked();
        let view = window_handle.root(cx).unwrap();
        (dir, store, view, *window_handle)
    }

    #[gpui_kit::test]
    fn atlas_lasso_to_gallery_pin_and_cross_modal_bridges(cx: &mut TestAppContext) {
        let (_dir, _store, view, handle) = setup_cross_modal_atlas_window(cx);
        let root_row = cx.read_entity(&view, |v, cx| {
            v.state().read(cx).explorer().unwrap().rows()[0].index()
        });
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.click(("row", root_row), cx);
        })
        .unwrap();
        cx.run_until_parked();

        // Toggle Cross-Modal Bridges overlay & Lasso tool and verify bridges exist.
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.find("atlas-bridges-toggle").visible());
            assert!(w.find("atlas-tool-lasso").visible());
            w.click("atlas-bridges-toggle", cx);
            w.click("atlas-tool-lasso", cx);
        })
        .unwrap();
        cx.run_until_parked();

        // Enclose the two cross-modal ocean files (PNG + WAV) in a lasso polygon.
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            let atlas = view.read(cx).stage().read(cx).atlas().clone();
            atlas.update(cx, |a, cx| {
                assert!(a.show_bridges);
                assert_eq!(a.layout.bridges.len(), 1);
                let pts: Vec<Point2D> = a
                    .layout
                    .nodes
                    .iter()
                    .filter(|n| n.path.to_string_lossy().contains("ocean_wave"))
                    .map(|n| n.pos)
                    .collect();
                assert_eq!(pts.len(), 2);
                let (min_x, max_x) = (pts[0].x.min(pts[1].x) - 0.12, pts[0].x.max(pts[1].x) + 0.12);
                let (min_y, max_y) = (pts[0].y.min(pts[1].y) - 0.12, pts[0].y.max(pts[1].y) + 0.12);
                a.apply_lasso_polygon(
                    &[
                        Point2D::new(min_x, min_y),
                        Point2D::new(max_x, min_y),
                        Point2D::new(max_x, max_y),
                        Point2D::new(min_x, max_y),
                    ],
                    cx,
                );
            });
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.find("atlas-lasso-bar").visible());
            assert_eq!(w.find("atlas-lasso-count").label(), Some("2 selected"));
            w.click("atlas-lasso-pin", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            cx.read_entity(&view, |v, cx| v.state().read(cx).smart_views().len()),
            1
        );

        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.click("atlas-lasso-gallery", cx);
        })
        .unwrap();
        cx.run_until_parked();

        assert_eq!(
            cx.read_entity(&view, |v, cx| v.state().read(cx).stage_view()),
            StageView::Gallery
        );
        assert_eq!(
            cx.read_entity(&view, |v, cx| v.state().read(cx).selected_count()),
            2
        );
    }
}

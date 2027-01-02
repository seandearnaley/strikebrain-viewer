//! GPU-native 2D Semantic Atlas stage view (`FolderLayout::Atlas`, `STR-71`).
//!
//! Renders every indexed file in the active folder as an interactive, zoomable
//! semantic constellation backed by [`crate::search::atlas`]:
//! - Progressive `PaCMAP` layout + SQLite `atlas_coords` warm-start cache
//! - `QuadTree`-accelerated frustum culling, hover hit-testing, and camera pan/zoom
//! - Semantic level-of-detail transition from modality-encoded vector glyphs to GPU-painted
//!   decoded thumbnails (`window.paint_image`) on zoom-in
//! - Optional audition of the sound under the pointer through the shared [`AudioEngine`]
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
use gpui_kit::base::{Presence, PresencePhase, PresenceSample, Transition};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::empty::{
    Empty, EmptyContent, EmptyHeader, EmptyMedia, EmptyMediaVariant, EmptyTitle,
};
use gpui_kit::component::slider::{SliderEvent, SliderState};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, v_flex};
use gpui_kit::{
    AnyElement, App, AppContext as _, Bounds, BoxShadow, ClickEvent, Context, Entity, FocusHandle,
    InteractiveElement as _, IntoElement, ParentElement as _, Pixels, Point, Render, Role,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, SvgRenderer, Task,
    TestSupportExt as _, Window, div, point, px,
};

use crate::audio::{AudioEngine, Audition};
use crate::explorer_panel::{IndexEvent, grouped};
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
/// In-memory thumbnail budget for Atlas detail tiles and inspector previews:
/// 64 MB, some 250 pictures on a 2x display. Files past it keep their glyphs.
const ATLAS_THUMB_BYTES: usize = 64 * 1024 * 1024;
const HOVER_REST: Duration = Duration::from_millis(100);
/// The box, in logical pixels, that a detail tile's picture is read for.
const DETAIL_THUMB_PX: f32 = 128.0;
/// The same for the picture in the inspector and the Hover Peek card.
const CARD_THUMB_PX: f32 = 280.0;
/// Maximum concurrent background thumbnail decodes pumped per frame.
const MAX_ATLAS_THUMB_LOADS: usize = 6;
/// Width of the floating right-side Inspector overlay card in logical pixels.
pub(super) const INSPECTOR_WIDTH_PX: f32 = 284.0;
/// Outer viewport margin for floating Atlas HUD cards and the Inspector.
pub(super) const OVERLAY_INSET_PX: f32 = 12.0;
/// Total right-edge horizontal span covered while the floating Inspector is open.
pub(super) const INSPECTOR_OCCUPIED_PX: f32 = INSPECTOR_WIDTH_PX + OVERLAY_INSET_PX;
/// Enter/exit motion duration for floating Atlas overlay panels (`Inspector`, `Compass`, `Lasso`).
pub(super) const OVERLAY_MOTION_MS: u64 = 160;
/// Snappy enter/exit motion duration for the non-occluding near-node Hover Peek card.
pub(super) const HOVER_MOTION_MS: u64 = 110;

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

    /// Centers `pt` in the unobstructed viewport left of an overlaid right panel,
    /// zooming in to at least `min_zoom` if currently further out.
    pub(super) fn focus_world_with_right_inset(
        &mut self,
        pt: Point2D,
        min_zoom: f32,
        bounds: Bounds<Pixels>,
        right_inset_px: f32,
    ) {
        self.zoom = self.zoom.max(min_zoom).clamp(MIN_ZOOM, MAX_ZOOM);
        let width = bounds.size.width.as_f32();
        let offset_x = if width > right_inset_px + 120.0 {
            (right_inset_px * 0.5) / self.scale_px(bounds).max(1e-3)
        } else {
            0.0
        };
        self.center = Point2D::new(pt.x + offset_x, pt.y);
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

impl AtlasKey {
    fn is_of_same_files(&self, other: &Self) -> bool {
        (&self.scope, &self.roots, self.profile) == (&other.scope, &other.roots, other.profile)
    }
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
    Ready(Result<Box<AtlasLayout>, String>),
}

/// The nodes the sidebar's filter lets through.
struct Shown {
    kind: KindFilter,
    query: String,
    nodes: Rc<[bool]>,
    count: usize,
}

pub(super) struct DriftState {
    pub(super) enabled: bool,
    pub(super) slider: Entity<SliderState>,
    _moved: Subscription,
}

impl DriftState {
    fn new(cx: &mut Context<AtlasView>) -> Self {
        let slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(1.0)
                .step(0.005)
                .default_value(1.0)
        });
        let moved = cx.subscribe(&slider, |this, _, event: &SliderEvent, cx| {
            if matches!(event, SliderEvent::Change(_)) {
                this.prune_faded_hover(cx);
                cx.notify();
            }
        });
        Self {
            enabled: false,
            slider,
            _moved: moved,
        }
    }
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "a slider picks no nanosecond of a span of months"
)]
fn date_at(first: i64, last: i64, share: f32) -> i64 {
    if share >= 1.0 {
        return last;
    }
    let span = (last - first) as f64;
    first.saturating_add((span * f64::from(share.max(0.0))).round() as i64)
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
    load_error: Option<SharedString>,
    pub(super) progress: Option<(usize, usize)>,
    /// Shared with the frame being painted and with projections under way.
    pub(super) layout: Arc<AtlasLayout>,
    /// Worked out once for each layout and filter.
    shown: Option<Shown>,
    pub(super) camera: AtlasCamera,
    compass: CompassState,
    pub(super) last_bounds: Rc<Cell<Bounds<Pixels>>>,
    pub(super) canvas_focus: FocusHandle,
    pub(super) hovered: Option<usize>,
    pub(super) last_hover_node: Option<usize>,
    pub(super) selected: Option<usize>,
    pub(super) last_inspector_node: Option<usize>,
    pub(super) drag: Option<DragState>,
    pub(super) tool: AtlasTool,
    pub(super) show_bridges: bool,
    pub(super) lasso_draft: Vec<Point2D>,
    pub(super) lasso_selected: HashSet<usize>,
    pub(super) last_lasso_count: usize,
    pub(super) bridge_anchor: Option<usize>,
    pub(super) geodesic_path: Vec<usize>,
    pub(super) geodesic_mode: crate::search::geodesic::GeodesicMode,
    pub(super) drift: DriftState,
    pub(super) hover_audition: bool,
    audition: Audition,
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
            resources: session.indexing_resources,
            media_enabled: session.media_indexing.is_enabled(),
            vision_detail: session.vision_detail,
        };
        let compass = CompassState::new(window, cx);
        let drift = DriftState::new(cx);
        let svg = cx.svg_renderer();
        let mut this = Self {
            state,
            search_store,
            search_settings,
            audition: Audition::new(audio_engine.clone()),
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
            load_error: None,
            progress: None,
            layout: Arc::default(),
            shown: None,
            camera: AtlasCamera::default(),
            compass,
            last_bounds: Rc::new(Cell::new(Bounds::default())),
            canvas_focus: cx.focus_handle(),
            hovered: None,
            last_hover_node: None,
            selected: None,
            last_inspector_node: None,
            drag: None,
            tool: AtlasTool::default(),
            show_bridges: false,
            lasso_draft: Vec::new(),
            lasso_selected: HashSet::new(),
            last_lasso_count: 0,
            bridge_anchor: None,
            geodesic_path: Vec::new(),
            geodesic_mode: crate::search::geodesic::GeodesicMode::default(),
            drift,
            hover_audition: false,
            cancel: Arc::new(AtomicBool::new(false)),
            gen_id: 0,
            load_task: None,
            stream_task: None,
            _subscriptions: [observe, library],
        };
        this.sync(cx);
        this
    }

    /// Whether the Atlas canvas or any Concept Compass text input currently holds focus.
    pub(crate) fn contains_focused(&self, window: &Window, cx: &App) -> bool {
        self.canvas_focus.contains_focused(window, cx) || self.compass.contains_focused(window, cx)
    }

    /// Moves keyboard focus onto the Atlas canvas for arrow-key node picking.
    pub(crate) fn focus_canvas(&self, window: &mut Window, cx: &mut App) {
        window.focus(&self.canvas_focus, cx);
    }

    pub(super) fn is_node_interactive(
        &self,
        idx: usize,
        shown: &[bool],
        drift_cutoff_ns: Option<i64>,
    ) -> bool {
        let Some(node) = self.layout.nodes.get(idx) else {
            return false;
        };
        shown.get(idx).copied().unwrap_or(true)
            && drift_cutoff_ns.is_none_or(|cut| node.modified <= cut)
    }

    pub(super) fn step_keyboard_selection(&mut self, forward: bool, cx: &mut Context<Self>) {
        let shown = Rc::clone(&self.shown(cx).nodes);
        let drift_cutoff = self.drift_state(cx).map(|(cut, _, _, _)| cut);
        let mut active: Vec<usize> = (0..self.layout.nodes.len())
            .filter(|&idx| self.is_node_interactive(idx, &shown, drift_cutoff))
            .collect();
        if active.is_empty() {
            return;
        }
        active.sort_by(|&a, &b| {
            let pa = self.layout.nodes[a].pos;
            let pb = self.layout.nodes[b].pos;
            pa.x.total_cmp(&pb.x).then_with(|| pb.y.total_cmp(&pa.y))
        });
        let next = match self
            .selected
            .and_then(|sel| active.iter().position(|&idx| idx == sel))
        {
            Some(pos) if forward => active[(pos + 1) % active.len()],
            Some(pos) => active[(pos + active.len() - 1) % active.len()],
            None if forward => active[0],
            None => *active.last().expect("non-empty active list"),
        };
        self.select_node(Some(next), true, cx);
    }

    pub(super) fn open_selected_by_key(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(idx) = self.selected else {
            return false;
        };
        self.open_node(idx, cx);
        true
    }

    pub(super) fn audition_selected_by_key(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(idx) = self.selected else {
            return false;
        };
        let Some(node) = self.layout.nodes.get(idx) else {
            return false;
        };
        if node.kind != MediaKind::Audio {
            return false;
        }
        let path: Arc<Path> = node.path.as_path().into();
        self.toggle_audition_path(path, cx);
        true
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
                    .current_node()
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
            // Another folder's files: none shows, nor opens, meanwhile.
            self.layout = Arc::default();
            self.shown = None;
            self.hovered = None;
            self.last_hover_node = None;
            self.selected = None;
            self.last_inspector_node = None;
            self.drag = None;
            self.lasso_draft.clear();
            self.lasso_selected.clear();
            self.last_lasso_count = 0;
            self.bridge_anchor = None;
            self.geodesic_path.clear();
            self.drift = DriftState::new(cx);
            self.camera.reset();
            self.compass.clear_for_new_scope();
            self.stop_audition();
        }
        self.roots = roots;
        self.prune_faded_hover(cx);
        self.ensure_loaded(cx);
        cx.notify();
    }

    pub(crate) fn on_hidden(&mut self, cx: &mut Context<Self>) {
        self.stop_audition();
        self.stop_thumbs();
        self.cancel.store(true, Ordering::Relaxed);
        self.load_task = None;
        self.stream_task = None;
        self.drag = None;
        self.lasso_draft.clear();
        self.hovered = None;
        self.last_hover_node = None;
        if self.loading || self.load_error.is_some() {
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
            IndexEvent::IndexMoved
            | IndexEvent::Reconciled(crate::search::library::ReconcileDelta::ReloadAll) => {
                self.invalidate_index(cx);
            }
            IndexEvent::Committed(_)
            | IndexEvent::Reconciled(crate::search::library::ReconcileDelta::Pruned(_))
            | IndexEvent::StopSearch(_) => {}
        }
    }

    fn invalidate_index(&mut self, cx: &mut Context<Self>) {
        self.index_rev = self.index_rev.wrapping_add(1);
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
        let shown = Rc::clone(&self.shown(cx).nodes);
        let drift_cutoff = self.drift_state(cx).map(|(cut, _, _, _)| cut);
        let hits = self.layout.quadtree.query_polygon(polygon);
        self.lasso_selected = hits
            .into_iter()
            .filter(|&idx| self.is_node_interactive(idx, &shown, drift_cutoff))
            .collect();
        if !self.lasso_selected.is_empty() {
            self.last_lasso_count = self.lasso_selected.len();
            self.clear_geodesic(cx);
        }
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

    /// Dismisses transient Atlas state on `Esc`: lasso, then inspector, then storyboard.
    /// Returns `false` when nothing remained to dismiss so the caller can focus the Explorer.
    pub(crate) fn dismiss(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.lasso_selected.is_empty() || !self.lasso_draft.is_empty() {
            self.clear_lasso(cx);
            return true;
        }
        if self.selected.is_some() {
            self.select_node(None, false, cx);
            return true;
        }
        let telling = self.bridge_anchor.is_some() || self.tells_storyboard();
        self.clear_geodesic(cx);
        telling
    }

    pub(super) fn tells_storyboard(&self) -> bool {
        self.geodesic_path.len() >= 2
    }

    pub(crate) fn pointed_path(&self) -> Option<PathBuf> {
        let node = self.layout.nodes.get(self.selected?)?;
        Some(node.path.clone())
    }

    pub(super) fn clear_geodesic(&mut self, cx: &mut Context<Self>) {
        if self.bridge_anchor.is_some() || !self.geodesic_path.is_empty() {
            self.bridge_anchor = None;
            self.geodesic_path.clear();
            cx.notify();
        }
    }

    pub(super) fn trigger_bridge_node(&mut self, idx: usize, cx: &mut Context<Self>) {
        if idx >= self.layout.nodes.len() {
            return;
        }
        match self.bridge_anchor {
            None => {
                self.bridge_anchor = Some(idx);
                self.geodesic_path.clear();
            }
            Some(start) if start == idx => {
                self.bridge_anchor = None;
                self.geodesic_path.clear();
            }
            Some(start) => {
                self.lasso_selected.clear();
                self.lasso_draft.clear();
                self.geodesic_path = crate::search::geodesic::build_geodesic_path(
                    &self.layout.centroids,
                    &self.layout.neighbors,
                    start,
                    idx,
                    6,
                    self.geodesic_mode,
                );
            }
        }
        cx.notify();
    }

    pub(super) fn set_geodesic_mode(
        &mut self,
        mode: crate::search::geodesic::GeodesicMode,
        cx: &mut Context<Self>,
    ) {
        if self.geodesic_mode == mode {
            return;
        }
        self.geodesic_mode = mode;
        if let (Some(&start), Some(&end)) = (self.geodesic_path.first(), self.geodesic_path.last())
        {
            self.geodesic_path = crate::search::geodesic::build_geodesic_path(
                &self.layout.centroids,
                &self.layout.neighbors,
                start,
                end,
                6,
                self.geodesic_mode,
            );
        }
        cx.notify();
    }

    pub(super) fn open_geodesic_storyboard(&mut self, cx: &mut Context<Self>) {
        let paths: Vec<PathBuf> = self
            .geodesic_path
            .iter()
            .filter_map(|&idx| self.layout.nodes.get(idx).map(|n| n.path.clone()))
            .collect();
        if paths.is_empty() {
            return;
        }
        self.stop_audition();
        self.state
            .update(cx, |s, cx| s.open_storyboard_gallery(&paths, cx));
    }

    pub(super) fn toggle_drift(&mut self, cx: &mut Context<Self>) {
        self.drift.enabled = !self.drift.enabled;
        self.prune_faded_hover(cx);
        cx.notify();
    }

    fn prune_faded_hover(&mut self, cx: &mut Context<Self>) {
        let Some(idx) = self.hovered else {
            return;
        };
        let shown = Rc::clone(&self.shown(cx).nodes);
        let drift_cutoff = self.drift_state(cx).map(|(cut, _, _, _)| cut);
        if !self.is_node_interactive(idx, &shown, drift_cutoff) {
            self.set_hovered(None, cx);
        }
    }

    pub(super) fn drift_bounds_ns(&self) -> Option<(i64, i64)> {
        let mut min_t = i64::MAX;
        let mut max_t = i64::MIN;
        for node in &self.layout.nodes {
            if node.modified > 0 {
                min_t = min_t.min(node.modified);
                max_t = max_t.max(node.modified);
            }
        }
        (min_t < max_t).then_some((min_t, max_t))
    }

    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        reason = "a tenth of a span of months needs no nanosecond"
    )]
    pub(super) fn drift_state(&mut self, cx: &App) -> Option<(i64, i64, usize, usize)> {
        if !self.drift.enabled {
            return None;
        }
        let (min_t, max_t) = self.drift_bounds_ns()?;
        let cutoff = date_at(min_t, max_t, self.drift.slider.read(cx).value().end());
        let window_ns = (((max_t - min_t) as f64 * 0.10).round() as i64).max(1);
        let shown = self.shown(cx);
        let (nodes, total) = (Rc::clone(&shown.nodes), shown.count);
        let visible = std::iter::zip(&self.layout.nodes, nodes.iter())
            .filter(|(node, shown)| **shown && node.modified <= cutoff)
            .count();
        Some((cutoff, window_ns, visible, total))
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

    /// Selects `idx` and optionally centers the camera on it in the unobstructed canvas area.
    pub(super) fn select_node(
        &mut self,
        idx: Option<usize>,
        focus_camera: bool,
        cx: &mut Context<Self>,
    ) {
        self.selected = idx;
        if let Some(i) = idx {
            self.last_inspector_node = Some(i);
            if focus_camera && let Some(node) = self.layout.nodes.get(i) {
                let bounds = self.last_bounds.get();
                self.camera.focus_world_with_right_inset(
                    node.pos,
                    THUMB_DETAIL_ZOOM,
                    bounds,
                    INSPECTOR_OCCUPIED_PX,
                );
            }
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
        if let Some(i) = next {
            self.last_hover_node = Some(i);
        }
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

    /// Returns the committed node index displayed in the floating side inspector.
    ///
    /// Transient hover drives the non-occluding near-node Hover Peek card instead of
    /// mounting the inspector, keeping the canvas layout 100% invariant.
    pub(super) fn active_inspector_index(&self) -> Option<usize> {
        self.selected.filter(|&idx| idx < self.layout.nodes.len())
    }

    /// Returns the hovered node index eligible for the near-node Hover Peek card.
    pub(super) fn hover_peek_index(&self) -> Option<usize> {
        if self.drag.is_some_and(|d| d.moved) || !self.lasso_draft.is_empty() {
            return None;
        }
        self.hovered
            .filter(|&idx| idx < self.layout.nodes.len() && Some(idx) != self.selected)
    }

    /// The nodes the sidebar's filter lets through, by its own rule.
    fn shown(&mut self, cx: &App) -> &Shown {
        let state = self.state.read(cx);
        let (kind, text) = (state.kind(), state.query());
        let known = self
            .shown
            .take()
            .filter(|shown| shown.kind == kind && shown.query == text);
        let shown = known.unwrap_or_else(|| {
            let query = Query::parse(text);
            let passes = |node: &AtlasNode| {
                node.kind.matches_filter(kind)
                    && folder::names_pass(&query, &self.roots, &node.path)
            };
            let nodes: Rc<[bool]> = self.layout.nodes.iter().map(passes).collect();
            Shown {
                kind,
                query: text.to_owned(),
                count: nodes.iter().filter(|&&shown| shown).count(),
                nodes,
            }
        });
        self.shown.insert(shown)
    }

    /// Replaces the layout, whose nodes are in path order. What was chosen
    /// or pointed at stays with its file, and goes with one that is gone.
    fn install_layout(&mut self, layout: AtlasLayout) {
        let was = std::mem::replace(&mut self.layout, Arc::new(layout));
        let now = &self.layout.nodes;
        let moved = |index: usize| {
            let path = &was.nodes.get(index)?.path;
            now.binary_search_by(|node| node.path.cmp(path)).ok()
        };
        self.selected = self.selected.and_then(moved);
        self.last_inspector_node = self.last_inspector_node.and_then(moved);
        self.hovered = self.hovered.and_then(moved);
        self.last_hover_node = self.last_hover_node.and_then(moved);
        self.lasso_selected = self
            .lasso_selected
            .iter()
            .filter_map(|&index| moved(index))
            .collect();
        self.bridge_anchor = self.bridge_anchor.and_then(moved);
        let steps = self.geodesic_path.iter();
        let storyboard: Option<Vec<usize>> = steps.map(|&index| moved(index)).collect();
        self.geodesic_path = storyboard.unwrap_or_default();
        self.shown = None;
        self.compass.atlas_positions = now.iter().map(|node| node.pos).collect();
    }

    pub(crate) fn release_audition(&mut self, paths: &[PathBuf]) {
        self.audition.release(paths);
    }

    pub(super) fn stop_audition(&mut self) {
        self.audition.stop();
    }

    pub(super) fn toggle_audition_path(&mut self, path: Arc<Path>, cx: &mut Context<Self>) {
        self.audition.toggle(path, 0, |this| &mut this.audition, cx);
    }

    fn start_hover_audition(&mut self, path: Arc<Path>, cx: &mut Context<Self>) {
        if !self.audio_engine.is_playing_path(&path) {
            self.audition
                .play(path, 0, HOVER_REST, |this| &mut this.audition, cx);
        }
    }

    fn stop_thumbs(&mut self) {
        for load in self.thumb_loads.values() {
            load.stop.store(true, Ordering::Relaxed);
        }
        self.thumb_loads.clear();
    }

    fn retry(&mut self, cx: &mut Context<Self>) {
        self.loaded_key = None;
        self.ensure_loaded(cx);
        cx.notify();
    }

    fn ensure_loaded(&mut self, cx: &mut Context<Self>) {
        let Some(store) = self.search_store.clone() else {
            self.layout = Arc::default();
            self.shown = None;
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
        let building = self.loaded_key.as_ref().filter(|_| self.loading);
        if self.loaded_key.as_ref() == Some(&key)
            || building.is_some_and(|b| b.is_of_same_files(&key))
        {
            return;
        }

        self.cancel.store(true, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Arc::clone(&cancel);
        self.gen_id = self.gen_id.wrapping_add(1);
        let gen_id = self.gen_id;
        self.loaded_key = Some(key);
        self.loading = true;
        self.load_error = None;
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
                let msg = match result {
                    Ok(layout) => Ok(Box::new(layout)),
                    Err(err) => Err(format!("{err:#}")),
                };
                let _sent = tx.unbounded_send(AtlasMessage::Ready(msg));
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
                        AtlasMessage::Ready(Ok(layout)) => {
                            view.load_error = None;
                            view.finish_load(*layout, cx);
                            view.ensure_loaded(cx);
                            false
                        }
                        AtlasMessage::Ready(Err(err)) => {
                            view.load_error = Some(err.into());
                            view.finish_load(AtlasLayout::default(), cx);
                            view.ensure_loaded(cx);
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

    fn finish_load(&mut self, layout: AtlasLayout, cx: &mut Context<Self>) {
        self.install_layout(layout);
        self.loading = false;
        self.progress = None;
        if self.compass.mode == AtlasMode::Compass {
            self.apply_compass_projection(cx);
        }
        cx.notify();
    }

    /// The nodes drawn with their pictures, nearest the middle first: those
    /// on screen once zoomed in, as far as the thumbnails' budget goes.
    fn detailed(&mut self, window: &Window, cx: &App) -> Vec<(usize, Arc<Path>)> {
        let bounds = self.last_bounds.get();
        if self.camera.zoom < THUMB_DETAIL_ZOOM
            || bounds.size.width <= px(1.)
            || bounds.size.height <= px(1.)
        {
            return Vec::new();
        }
        let (min_x, min_y, max_x, max_y) = self.camera.visible_world_rect(bounds, 48.0);
        let mut visible = Vec::new();
        self.layout
            .quadtree
            .query_rect(min_x, min_y, max_x, max_y, &mut visible);
        let shown = Rc::clone(&self.shown(cx).nodes);
        let drift_cutoff = self.drift_state(cx).map(|(cut, _, _, _)| cut);
        visible.retain(|&ix| {
            self.layout.nodes[ix].kind != MediaKind::Text
                && self.is_node_interactive(ix, &shown, drift_cutoff)
        });
        let from_middle = |ix: usize| self.layout.nodes[ix].pos.dist_sq(self.camera.center);
        let nearer =
            |a: &usize, b: &usize| from_middle(*a).total_cmp(&from_middle(*b)).then(a.cmp(b));
        let fit = thumb_box(DETAIL_THUMB_PX, window);
        let most = self.thumbs.most_affordable(fit);
        if most < visible.len() {
            visible.select_nth_unstable_by(most, nearer);
            visible.truncate(most);
        }
        visible.sort_unstable_by(nearer);
        let mut detailed: Vec<(usize, Arc<Path>)> = visible
            .into_iter()
            .map(|ix| (ix, self.layout.nodes[ix].path.as_path().into()))
            .collect();
        // The cards' pictures come out of the same budget.
        let mut paths = self.card_paths();
        let cards = paths.len();
        paths.extend(detailed.iter().map(|(_, path)| Arc::clone(path)));
        let count = self.thumbs.affordable(&paths, fit);
        detailed.truncate(count.saturating_sub(cards));
        detailed
    }

    /// The files whose pictures the inspector and the Hover Peek card show.
    fn card_paths(&self) -> Vec<Arc<Path>> {
        [self.active_inspector_index(), self.hover_peek_index()]
            .into_iter()
            .flatten()
            .filter_map(|ix| self.layout.nodes.get(ix))
            .map(|node| node.path.as_path().into())
            .collect()
    }

    /// Reads the pictures the cards and the `detailed` nodes lack.
    fn pump_thumbnails(
        &mut self,
        detailed: &[(usize, Arc<Path>)],
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        for path in self.card_paths() {
            self.pump_thumb(path, CARD_THUMB_PX, window, cx);
        }
        for (_, path) in detailed {
            self.pump_thumb(Arc::clone(path), DETAIL_THUMB_PX, window, cx);
        }
    }

    fn pump_thumb(
        &mut self,
        path_arc: Arc<Path>,
        target_px: f32,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if !path_arc.is_absolute()
            || self.thumb_loads.len() >= MAX_ATLAS_THUMB_LOADS
            || self.thumb_loads.contains_key(&path_arc)
        {
            return;
        }
        let fit = thumb_box(target_px, window);
        let tree_gen = self.state.read(cx).staged().0;
        let Some(Reading { held }) = self.thumbs.wants(&path_arc, tree_gen, fit) else {
            return;
        };
        let name = file_name(&path_arc);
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

    fn toolbar_count_text(&mut self, cx: &App) -> String {
        let total = self.layout.nodes.len();
        if self.loading && total == 0 {
            return "Building Atlas…".into();
        }
        if total == 0 {
            return "0 indexed".into();
        }
        let matching = self.shown(cx).count;
        if let Some((step, max_steps)) = self.progress
            && max_steps > 0
        {
            return format!("{} indexed · {step}/{max_steps}", grouped(total));
        }
        if matching != total {
            format!("{} of {} indexed", grouped(matching), grouped(total))
        } else if self.layout.clusters.len() > 1 {
            let topics = self.layout.clusters.len();
            format!("{} indexed · {topics} topics", grouped(total))
        } else {
            format!("{} indexed", grouped(total))
        }
    }

    fn render_toolbar(&mut self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let count = self.toolbar_count_text(cx);
        let state = self.state.read(cx);
        let total = state
            .current_node()
            .map_or(0, |(e, id)| e.visible_child_count(id));
        let filtered = state
            .explorer()
            .is_some_and(explorer::Explorer::is_filter_active);
        let toolbar = folder::Toolbar {
            sort: state.sort(),
            crop: state.tile_crop(),
            count: total,
            count_override: Some(count),
            folder: Some(folder::FolderToolbar {
                layout: FolderLayout::Atlas,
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
}

impl Render for AtlasView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let detailed = self.detailed(window, cx);
        self.pump_thumbnails(&detailed, window, cx);
        let body: AnyElement = if self.loading && self.layout.nodes.is_empty() {
            render_loading(self.progress, cx)
        } else if self.load_error.is_some() {
            render_error(cx.listener(|this, _, _, cx| this.retry(cx)), cx)
        } else if self.layout.nodes.is_empty() {
            render_empty(cx)
        } else {
            let inspector_presence = Presence::new(
                "atlas-inspector-presence",
                self.active_inspector_index().is_some(),
            )
            .transition(Transition::new(Duration::from_millis(OVERLAY_MOTION_MS)))
            .sample(window, cx);
            let canvas = self.render_canvas(&detailed, inspector_presence.progress, window, cx);
            let top_overlay = self.render_top_overlay(window, cx);
            let controls = self.render_hud_controls(cx);
            let lasso_bar = self.render_lasso_bar(window, cx);
            let geodesic_bar = self.render_geodesic_bar(window, cx);
            let drift_bar = self.render_drift_bar(inspector_presence.progress, cx);
            let inspector = self.render_inspector_overlay(inspector_presence, cx);
            let hover_peek = self.render_hover_peek_overlay(window, cx);

            div()
                .id("atlas-viewport")
                .relative()
                .flex_1()
                .min_h_0()
                .w_full()
                .overflow_hidden()
                .child(canvas)
                .child(top_overlay)
                .child(controls)
                .children(lasso_bar)
                .children(geodesic_bar)
                .children(drift_bar)
                .children(inspector)
                .children(hover_peek)
                .into_any_element()
        };
        let theme = cx.theme();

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

fn render_error(
    retry: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    div()
        .id("atlas-error")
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
                                    Icon::new(Icons::TriangleAlert)
                                        .size_4()
                                        .text_color(theme.warning),
                                ),
                        )
                        .title(EmptyTitle::new().child("Couldn't read search index")),
                )
                .content(
                    EmptyContent::new()
                        .child(
                            Button::new("atlas-retry")
                                .outline()
                                .small()
                                .label("Retry")
                                .on_click(retry),
                        )
                        .child(
                            Button::new("atlas-open-indexing")
                                .outline()
                                .small()
                                .label("Index Settings…")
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
                            .label("Index Settings…")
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

/// The box, in device pixels, that a picture shown in `side` logical pixels
/// is read for.
fn thumb_box(side: f32, window: &Window) -> (u32, u32) {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "small positive thumbnail dimension scaled to device pixels"
    )]
    let side = (side * window.scale_factor().max(1.0)).ceil() as u32;
    (side, side)
}

pub(super) fn file_name(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .map_or_else(|| path.display().to_string(), str::to_owned)
}

/// Maps a [`PresenceSample`] to visual opacity while keeping frame 0 of an enter
/// transition observable/clickable (`> 0.0`) and fading smoothly from near-zero.
pub(super) fn presence_opacity(sample: PresenceSample) -> f32 {
    match sample.phase {
        PresencePhase::Present => 1.0,
        PresencePhase::Entering => sample.progress.max(0.02),
        PresencePhase::Exiting => sample.progress.clamp(0.0, 1.0),
        PresencePhase::Absent => 0.0,
    }
}

/// Canonical GPUI Kit popover elevation shadow scaled by `strength` (`0.0..=1.0`).
///
/// Mirrors `gpui-component`'s `popover_shadow` (1px translucent foreground ring plus
/// halved-sigma Tailwind `shadow-md`) so mid-fade panels ramp shadow ink cubically
/// and avoid bleeding a dark slab through translucent surfaces.
pub(super) fn scaled_popover_shadow(strength: f32, cx: &App) -> Vec<BoxShadow> {
    let s = strength.clamp(0.0, 1.0);
    let ring = cx.theme().foreground.alpha(0.10 * s);
    let ink = crate::theme::popover_shadow_ink(0.10 * s);
    vec![
        BoxShadow::new(px(0.), px(0.), ring)
            .blur_radius(px(0.))
            .spread_radius(px(1.)),
        BoxShadow::new(px(0.), px(4.), ink)
            .blur_radius(px(3.))
            .spread_radius(px(-1.)),
        BoxShadow::new(px(0.), px(2.), ink)
            .blur_radius(px(2.))
            .spread_radius(px(-2.)),
    ]
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        AnyWindowHandle, AppContext as _, Bounds, Context, Entity, InputEvent as _, Modifiers,
        MouseButton, MouseMoveEvent, MouseUpEvent, TestAppContext, Window, point, px, size,
    };

    use super::compass::{COMPASS_PRESETS, CompassPole, CompassPreset};
    use super::{
        AtlasCamera, AtlasView, INSPECTOR_OCCUPIED_PX, MAX_ZOOM, MIN_ZOOM, THUMB_DETAIL_ZOOM,
        Thumbs, date_at, file_name,
    };
    use crate::search::atlas::{AtlasLayout, Point2D};
    use crate::search::backend::WIDTH;
    use crate::search::geodesic::GeodesicMode;
    use crate::testing::{Indexed, click_row};
    use crate::{AppView, FolderLayout, Session, StageView};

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

    #[test]
    fn camera_focus_with_right_inset_centers_in_unobstructed_viewport() {
        let bounds = Bounds::new(point(px(240.), px(60.)), size(px(860.), px(640.)));
        let mut cam = AtlasCamera::default();
        let target = Point2D::new(0.35, -0.2);
        cam.focus_world_with_right_inset(target, THUMB_DETAIL_ZOOM, bounds, INSPECTOR_OCCUPIED_PX);

        let landed = cam.world_to_screen(target, bounds);
        let unobstructed_mid_x =
            bounds.origin.x.as_f32() + (bounds.size.width.as_f32() - INSPECTOR_OCCUPIED_PX) * 0.5;
        let mid_y = bounds.origin.y.as_f32() + bounds.size.height.as_f32() * 0.5;
        assert!((landed.x.as_f32() - unobstructed_mid_x).abs() < 0.5);
        assert!((landed.y.as_f32() - mid_y).abs() < 0.5);
        assert!((cam.zoom - THUMB_DETAIL_ZOOM).abs() < 1e-4);
    }

    fn setup_seeded_atlas_window(
        cx: &mut TestAppContext,
        initial_layout: FolderLayout,
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Entity<AppView>,
        AnyWindowHandle,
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

        let session = Session {
            search_dir: Some(store.path().to_owned()),
            folder_layout: initial_layout,
            ..Session::default()
        };
        let (handle, view) = crate::testing::open_app(cx, root, session);
        (dir, store, view, handle)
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
            let atlas = v.stage_entity().read(cx).atlas().read(cx);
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
            v.stage_entity()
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
            let atlas = view.read(cx).stage_entity().read(cx).atlas().clone();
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
            let atlas = v.stage_entity().read(cx).atlas().read(cx);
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
            v.stage_entity()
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
        Entity<AppView>,
        AnyWindowHandle,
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

        let session = Session {
            search_dir: Some(store.path().to_owned()),
            folder_layout: FolderLayout::Atlas,
            ..Session::default()
        };
        let (handle, view) = crate::testing::open_app(cx, root, session);
        (dir, store, view, handle)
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
            let atlas = view.read(cx).stage_entity().read(cx).atlas().clone();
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

    fn settle_atlas(cx: &mut TestAppContext, handle: AnyWindowHandle) {
        cx.executor().advance_clock(Duration::from_millis(240));
        cx.run_until_parked();
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.render_frame(cx);
        })
        .unwrap();
    }

    fn hover_point(
        cx: &mut TestAppContext,
        handle: AnyWindowHandle,
        position: gpui_kit::Point<gpui_kit::Pixels>,
    ) {
        cx.update_window(handle, |_, w, cx| {
            w.dispatch_event(
                MouseMoveEvent {
                    position,
                    pressed_button: None,
                    modifiers: Modifiers::default(),
                }
                .to_platform_input(),
                cx,
            );
            w.render_frame(cx);
        })
        .unwrap();
        settle_atlas(cx, handle);
    }

    struct SeededAtlas {
        _dir: tempfile::TempDir,
        _store: tempfile::TempDir,
        view: Entity<AppView>,
        handle: AnyWindowHandle,
        bounds: Bounds<gpui_kit::Pixels>,
        nodes: Vec<(gpui_kit::Point<gpui_kit::Pixels>, String)>,
    }

    fn open_seeded_atlas(cx: &mut TestAppContext) -> SeededAtlas {
        let (dir, store, view, handle) = setup_seeded_atlas_window(cx, FolderLayout::Atlas);
        let root_row = cx.read_entity(&view, |v, cx| {
            v.state().read(cx).explorer().unwrap().rows()[0].index()
        });
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.click(("row", root_row), cx);
        })
        .unwrap();
        cx.run_until_parked();

        let (bounds, nodes) = cx
            .update_window(handle, |_, w, cx| {
                w.render_frame(cx);
                let bounds = w.find("atlas-canvas").bounds();
                let atlas = view.read(cx).stage_entity().read(cx).atlas().read(cx);
                assert_eq!(atlas.layout.nodes.len(), 4);
                let nodes = atlas
                    .layout
                    .nodes
                    .iter()
                    .map(|n| {
                        (
                            atlas.camera.world_to_screen(n.pos, bounds),
                            file_name(&n.path),
                        )
                    })
                    .collect();
                (bounds, nodes)
            })
            .unwrap();
        SeededAtlas {
            _dir: dir,
            _store: store,
            view,
            handle,
            bounds,
            nodes,
        }
    }

    #[gpui_kit::test]
    fn an_atlas_that_could_not_be_read_is_read_again(cx: &mut TestAppContext) {
        for by_retry in [false, true] {
            let (dir, store, view, handle) = setup_seeded_atlas_window(cx, FolderLayout::Gallery);
            let root = explorer::canonical(dir.path()).unwrap();
            let profile = crate::ModelProfile::default();
            let index = crate::search::index_path(store.path(), profile, &root);
            let aside = index.with_extension("aside");
            fs::rename(&index, &aside).unwrap();
            fs::create_dir(&index).unwrap();
            let state = cx.read_entity(&view, |view, _| view.state().clone());
            let show = |cx: &mut TestAppContext, layout| {
                state.update(cx, |state, cx| state.set_folder_layout(layout, cx));
                cx.run_until_parked();
                cx.update_window(handle, |_, w, cx| w.render_frame(cx))
                    .unwrap();
            };
            let row = cx.read_entity(&state, |s, _| s.explorer().unwrap().rows()[0].index());
            cx.update_window(handle, |_, w, cx| {
                w.render_frame(cx);
                w.click(("row", row), cx);
            })
            .unwrap();
            show(cx, FolderLayout::Atlas);
            let atlas = cx.read_entity(&view, |v, cx| v.stage_entity().read(cx).atlas().clone());
            assert!(cx.read_entity(&atlas, |atlas, _| atlas.load_error.is_some()));

            fs::remove_dir(&index).unwrap();
            fs::rename(&aside, &index).unwrap();
            if by_retry {
                cx.update_window(handle, |_, w, cx| {
                    w.render_frame(cx);
                    w.click("atlas-retry", cx);
                })
                .unwrap();
                cx.run_until_parked();
            } else {
                show(cx, FolderLayout::Gallery);
                show(cx, FolderLayout::Atlas);
            }
            cx.read_entity(&atlas, |atlas, _| {
                assert!(atlas.load_error.is_none(), "retry: {by_retry}");
                assert_eq!(atlas.layout.nodes.len(), 4);
            });
        }
    }

    #[gpui_kit::test]
    fn atlas_hover_peek_and_inspector_overlay_cause_zero_canvas_layout_shift(
        cx: &mut TestAppContext,
    ) {
        let atlas = open_seeded_atlas(cx);
        let (view, handle, baseline_bounds) = (&atlas.view, atlas.handle, atlas.bounds);
        let (node0_screen, node0_name) = (&atlas.nodes[0].0, &atlas.nodes[0].1);
        let (node2_screen, node2_name) = (&atlas.nodes[2].0, &atlas.nodes[2].1);

        // 1. Hover node 0: Hover Peek appears beside node, Inspector stays closed, 0px shift.
        hover_point(cx, handle, *node0_screen);
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert_eq!(w.find("atlas-canvas").bounds(), baseline_bounds);
            let hover_card = w.find("atlas-hover-card");
            assert!(hover_card.visible());
            assert_eq!(hover_card.label(), Some(node0_name.as_str()));
            assert!(!hover_card.bounds().contains(node0_screen));
            assert!(w.try_find("atlas-inspector").is_none());
            let atlas = view.read(cx).stage_entity().read(cx).atlas().read(cx);
            assert_eq!(
                atlas
                    .camera
                    .world_to_screen(atlas.layout.nodes[0].pos, baseline_bounds),
                *node0_screen
            );
        })
        .unwrap();

        // 2. Click node 0: floating Inspector overlays the right edge with 0px canvas shift.
        cx.update_window(handle, |_, w, cx| {
            w.click_at("atlas-canvas", *node0_screen - baseline_bounds.origin, cx);
        })
        .unwrap();
        settle_atlas(cx, handle);

        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert_eq!(w.find("atlas-canvas").bounds(), baseline_bounds);
            let inspector = w.find("atlas-inspector");
            assert!(inspector.visible());
            assert_eq!(
                w.find("atlas-inspector-name").label(),
                Some(node0_name.as_str())
            );
            assert!(
                inspector.bounds().left() >= baseline_bounds.left()
                    && inspector.bounds().right() <= baseline_bounds.right()
                    && inspector.bounds().top() >= baseline_bounds.top()
                    && inspector.bounds().bottom() <= baseline_bounds.bottom()
            );
            assert!(w.try_find("atlas-hover-card").is_none());
        })
        .unwrap();

        // 3. Cross-hover node 2 while Inspector is open on node 0: Hover Peek previews node 2
        //    without replacing node 0 in the Inspector or shifting canvas geometry.
        hover_point(cx, handle, *node2_screen);
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert_eq!(w.find("atlas-canvas").bounds(), baseline_bounds);
            assert!(w.find("atlas-hover-card").visible());
            assert_eq!(
                w.find("atlas-hover-card").label(),
                Some(node2_name.as_str())
            );
            assert_eq!(
                w.find("atlas-inspector-name").label(),
                Some(node0_name.as_str())
            );
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn atlas_compass_overlay_pole_clearance_and_dismiss_cause_zero_layout_shift(
        cx: &mut TestAppContext,
    ) {
        let atlas = open_seeded_atlas(cx);
        let (handle, baseline_bounds) = (atlas.handle, atlas.bounds);
        let node0_local = atlas.nodes[0].0 - baseline_bounds.origin;

        // Open floating Inspector on node 0, then toggle Atlas -> Compass.
        cx.update_window(handle, |_, w, cx| {
            w.click_at("atlas-canvas", node0_local, cx);
        })
        .unwrap();
        settle_atlas(cx, handle);

        cx.update_window(handle, |_, w, cx| {
            w.click("atlas-mode-compass", cx);
        })
        .unwrap();
        settle_atlas(cx, handle);

        let east_pole_with_inspector = cx
            .update_window(handle, |_, w, cx| {
                w.render_frame(cx);
                assert_eq!(w.find("atlas-canvas").bounds(), baseline_bounds);
                assert!(w.find("compass-controls").visible());
                let inspector = w.find("atlas-inspector");
                let east = w.find("compass-pole-x-pos");
                assert!(east.visible());
                assert!(east.bounds().right() < inspector.bounds().left());
                east.bounds()
            })
            .unwrap();

        // Close Inspector via close button: unmounts cleanly and East pole glides back right.
        cx.update_window(handle, |_, w, cx| {
            w.click("atlas-inspector-close", cx);
        })
        .unwrap();
        settle_atlas(cx, handle);

        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert_eq!(w.find("atlas-canvas").bounds(), baseline_bounds);
            assert!(w.try_find("atlas-inspector").is_none());
            assert!(
                w.find("compass-pole-x-pos").bounds().right() > east_pole_with_inspector.right()
            );
        })
        .unwrap();

        // Switch back to Atlas, re-select node 0, and dismiss Inspector with Esc.
        cx.update_window(handle, |_, w, cx| {
            w.click("atlas-mode-atlas", cx);
        })
        .unwrap();
        settle_atlas(cx, handle);

        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert_eq!(w.find("atlas-canvas").bounds(), baseline_bounds);
            w.click_at("atlas-canvas", node0_local, cx);
        })
        .unwrap();
        settle_atlas(cx, handle);

        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.find("atlas-inspector").visible());
            w.press("escape", cx);
        })
        .unwrap();
        settle_atlas(cx, handle);

        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert_eq!(w.find("atlas-canvas").bounds(), baseline_bounds);
            assert!(w.try_find("atlas-inspector").is_none());
        })
        .unwrap();
    }

    /// The Atlas of one folder of files, given with their vectors.
    struct Map {
        files: Indexed,
        view: Entity<AppView>,
        atlas: Entity<AtlasView>,
        handle: AnyWindowHandle,
    }

    impl Map {
        fn open(cx: &mut TestAppContext, files: &[(&str, Vec<f32>)]) -> Self {
            let indexed = Indexed::new(files);
            let (handle, view) = indexed.open(cx, FolderLayout::Atlas);
            let atlas = cx.read_entity(&view, |v, cx| v.stage_entity().read(cx).atlas().clone());
            let map = Self {
                files: indexed,
                view,
                atlas,
                handle,
            };
            assert_eq!(map.names(cx).len(), files.len());
            map
        }

        fn names(&self, cx: &mut TestAppContext) -> Vec<String> {
            cx.read_entity(&self.atlas, |a, _| {
                let names = a.layout.nodes.iter().map(|node| file_name(&node.path));
                names.collect()
            })
        }

        /// The node of the file of this name.
        fn node(&self, cx: &mut TestAppContext, name: &str) -> usize {
            self.names(cx).iter().position(|n| n == name).unwrap()
        }

        fn storyboard_files(&self, cx: &mut TestAppContext) -> Vec<String> {
            let names = self.names(cx);
            cx.read_entity(&self.atlas, |a, _| {
                let steps = a.geodesic_path.iter();
                steps.map(|&node| names[node].clone()).collect()
            })
        }

        fn update<R>(
            &self,
            cx: &mut TestAppContext,
            act: impl FnOnce(&mut AtlasView, &mut Window, &mut Context<AtlasView>) -> R,
        ) -> R {
            let result = cx
                .update_window(self.handle, |_, window, cx| {
                    self.atlas.update(cx, |atlas, cx| act(atlas, window, cx))
                })
                .unwrap();
            cx.run_until_parked();
            result
        }
    }

    fn two_topics() -> [(&'static str, Vec<f32>); 4] {
        [
            ("ocean_dawn.txt", axis_vec(0, 10, 0.05)),
            ("ocean_tide.txt", axis_vec(0, 11, 0.06)),
            ("synth_lead.txt", axis_vec(1, 21, 0.06)),
            ("synth_pad.txt", axis_vec(1, 20, 0.05)),
        ]
    }

    #[gpui_kit::test]
    fn more_pictures_than_the_budget_holds_are_not_read_without_end(cx: &mut TestAppContext) {
        let names: Vec<String> = (0..12).map(|n| format!("shot_{n:02}.png")).collect();
        let files: Vec<_> = names
            .iter()
            .enumerate()
            .map(|(n, name)| (name.as_str(), axis_vec(n % 3, 10 + n, 0.3)))
            .collect();
        let map = Map::open(cx, &files);
        let draw = |cx: &mut TestAppContext| {
            cx.update_window(map.handle, |_, w, cx| w.render_frame(cx))
                .unwrap();
        };
        draw(cx);
        map.update(cx, |atlas, window, cx| {
            let (width, height) = super::thumb_box(super::DETAIL_THUMB_PX, window);
            let one = width as usize * height as usize * 4 + 1024;
            atlas.thumbs = Thumbs::with_budget(5 * one);
            atlas.camera.zoom = THUMB_DETAIL_ZOOM;
            // All in view, in one place.
            atlas.install_positions(&[Point2D::new(0., 0.); 12]);
            cx.notify();
        });
        for _ in 0..names.len() {
            draw(cx);
            cx.run_until_parked();
        }
        draw(cx);
        cx.read_entity(&map.atlas, |atlas, _| {
            assert_eq!(atlas.thumb_loads.len(), 0, "nothing left to read");
            assert!((5..12).contains(&atlas.thumbs.len()));
        });
    }

    #[gpui_kit::test]
    fn files_the_filter_fades_take_none_of_the_pictures_budget(cx: &mut TestAppContext) {
        let names: Vec<String> = (0..12)
            .map(|n| format!("{}_{n:02}.png", if n < 8 { "faded" } else { "kept" }))
            .collect();
        let files: Vec<_> = names
            .iter()
            .enumerate()
            .map(|(n, name)| (name.as_str(), axis_vec(n % 3, 10 + n, 0.3)))
            .collect();
        let map = Map::open(cx, &files);
        let draw = |cx: &mut TestAppContext| {
            cx.update_window(map.handle, |_, w, cx| w.render_frame(cx))
                .unwrap();
        };
        let state = cx.read_entity(&map.view, |view, _| view.state().clone());
        state.update(cx, |state, cx| state.set_query("kept", cx));
        draw(cx);
        let order = map.names(cx);
        map.update(cx, |atlas, window, cx| {
            let (width, height) = super::thumb_box(super::DETAIL_THUMB_PX, window);
            let one = width as usize * height as usize * 4 + 1024;
            atlas.thumbs = Thumbs::with_budget(5 * one);
            atlas.camera.zoom = THUMB_DETAIL_ZOOM;
            let farther = |name: &String| f32::from(name.starts_with("kept")) * 0.01;
            let positions = order.iter().map(|name| Point2D::new(farther(name), 0.));
            atlas.install_positions(&positions.collect::<Vec<_>>());
            cx.notify();
        });
        for _ in 0..names.len() {
            draw(cx);
            cx.run_until_parked();
        }
        let pictured = map.update(cx, |atlas, _, _| {
            let nodes = atlas.layout.nodes.iter();
            let paths: Vec<Arc<Path>> = nodes.map(|node| node.path.as_path().into()).collect();
            let mut held = paths;
            held.retain(|path| atlas.thumbs.get(path).is_some());
            let mut held: Vec<_> = held.iter().map(|path| file_name(path)).collect();
            held.sort();
            held
        });
        assert_eq!(pictured, names[8..]);
    }

    #[gpui_kit::test]
    fn what_was_chosen_stays_with_its_file_when_the_index_changes(cx: &mut TestAppContext) {
        let map = Map::open(cx, &two_topics());
        let pad = map.node(cx, "synth_pad.txt");
        let tide = map.node(cx, "ocean_tide.txt");
        map.update(cx, |atlas, _, cx| {
            atlas.trigger_bridge_node(tide, cx);
            atlas.trigger_bridge_node(pad, cx);
            atlas.select_node(Some(pad), false, cx);
            atlas.lasso_selected = [tide, pad].into();
        });
        let storyboard = map.storyboard_files(cx);
        assert_eq!(
            (storyboard.len(), storyboard[0].as_str()),
            (4, "ocean_tide.txt")
        );
        // One that sorts first, so that every file's place moves on.
        map.files.add(&[("a_first.txt", axis_vec(1, 22, 0.05))]);
        map.update(cx, |atlas, _, cx| atlas.invalidate_index(cx));
        assert_eq!(map.names(cx).len(), 5);

        let (now_pad, now_tide) = (
            map.node(cx, "synth_pad.txt"),
            map.node(cx, "ocean_tide.txt"),
        );
        assert_ne!(now_pad, pad);
        cx.read_entity(&map.atlas, |atlas, _| {
            assert_eq!(atlas.selected, Some(now_pad));
            assert_eq!(atlas.last_inspector_node, Some(now_pad));
            assert_eq!(atlas.lasso_selected, [now_pad, now_tide].into());
            assert_eq!(atlas.bridge_anchor, Some(now_tide));
        });
        assert_eq!(map.storyboard_files(cx), storyboard);
    }

    #[gpui_kit::test]
    fn a_storyboard_goes_with_a_file_that_is_gone(cx: &mut TestAppContext) {
        let map = Map::open(
            cx,
            &[
                ("a/ocean_dawn.txt", axis_vec(0, 10, 0.05)),
                ("a/ocean_tide.txt", axis_vec(0, 11, 0.06)),
                ("b/synth_pad.txt", axis_vec(1, 20, 0.05)),
            ],
        );
        let show = |cx: &mut TestAppContext, folder: &str| {
            click_row(cx, map.handle, &map.view, &map.files.root.join(folder));
            cx.run_until_parked();
        };
        show(cx, "a");
        let without_pad = cx.read_entity(&map.atlas, |a, _| AtlasLayout::clone(&a.layout));
        show(cx, "");
        map.update(cx, |atlas, _, cx| {
            atlas.trigger_bridge_node(0, cx);
            atlas.trigger_bridge_node(2, cx);
        });
        assert_eq!(map.storyboard_files(cx).len(), 3);
        map.update(cx, |atlas, _, _| atlas.install_layout(without_pad));
        assert_eq!(map.storyboard_files(cx), Vec::<String>::new());
    }

    #[test]
    fn the_timelines_end_is_the_last_files_date() {
        let last = 100_000_000_000_000_007;
        assert_eq!(date_at(0, last, 1.0), last);
        assert_eq!(date_at(10, 30, 0.5), 20);
        assert_eq!(date_at(10, 30, 0.0), 10);
    }

    #[gpui_kit::test]
    fn a_map_being_built_is_finished_when_the_index_changes(cx: &mut TestAppContext) {
        let map = Map::open(cx, &two_topics());
        cx.update_window(map.handle, |_, _, cx| {
            map.atlas.update(cx, |atlas, cx| {
                atlas.invalidate_index(cx);
                let first = Arc::clone(&atlas.cancel);
                atlas.invalidate_index(cx);
                atlas.invalidate_index(cx);
                assert!(!first.load(Ordering::Relaxed));
                assert!(Arc::ptr_eq(&first, &atlas.cancel));
            });
        })
        .unwrap();
        let first = cx.read_entity(&map.atlas, |atlas, _| Arc::clone(&atlas.cancel));
        cx.run_until_parked();
        cx.read_entity(&map.atlas, |atlas, _| {
            assert!(!Arc::ptr_eq(&first, &atlas.cancel), "built again after it");
            assert!(!atlas.loading);
        });
    }

    #[gpui_kit::test]
    fn copy_path_copies_the_file_selected_in_the_atlas(cx: &mut TestAppContext) {
        let map = Map::open(cx, &two_topics());
        let copied = |cx: &mut TestAppContext| {
            cx.update_window(map.handle, |_, w, cx| {
                w.render_frame(cx);
                w.dispatch_action(Box::new(crate::keys::CopyPath), cx);
            })
            .unwrap();
            cx.run_until_parked();
            cx.read_from_clipboard().and_then(|item| item.text())
        };
        let tide = map.node(cx, "ocean_tide.txt");
        map.update(cx, |atlas, window, cx| {
            window.focus(&atlas.canvas_focus, cx);
            atlas.select_node(Some(tide), false, cx);
        });
        let folder = map.files.root.to_string_lossy().into_owned();
        let file = map.files.root.join("ocean_tide.txt");
        assert_eq!(copied(cx), Some(file.to_string_lossy().into_owned()));
        map.update(cx, |atlas, _, cx| atlas.select_node(None, false, cx));
        assert_eq!(copied(cx), Some(folder));
    }

    const AROUND_THE_WHOLE_MAP: [Point2D; 4] = [
        Point2D::new(-2., -2.),
        Point2D::new(2., -2.),
        Point2D::new(2., 2.),
        Point2D::new(-2., 2.),
    ];

    #[gpui_kit::test]
    fn a_storyboard_is_built_from_the_inspector_and_opened(cx: &mut TestAppContext) {
        let map = Map::open(cx, &two_topics());
        let click = |cx: &mut TestAppContext, id: &'static str| {
            settle_atlas(cx, map.handle);
            cx.update_window(map.handle, |_, w, cx| w.click(id, cx))
                .unwrap();
            settle_atlas(cx, map.handle);
        };
        for name in ["ocean_dawn.txt", "synth_pad.txt"] {
            let node = map.node(cx, name);
            map.update(cx, |atlas, _, cx| atlas.select_node(Some(node), false, cx));
            click(cx, "atlas-inspector-bridge");
        }
        let steps = cx.update_window(map.handle, |_, w, _| {
            w.find("atlas-geodesic-count").label().map(str::to_owned)
        });
        assert_eq!(steps.unwrap().as_deref(), Some("4 steps"));
        click(cx, "atlas-geodesic-manifold");
        assert_eq!(
            cx.read_entity(&map.atlas, |atlas, _| atlas.geodesic_mode),
            GeodesicMode::ShortestPath
        );
        click(cx, "atlas-geodesic-storyboard");
        cx.read_entity(&map.view, |view, cx| {
            let state = view.state().read(cx);
            assert_eq!(state.stage_view(), StageView::Gallery);
            assert!(state.selected_count() >= 2);
        });
    }

    #[gpui_kit::test]
    fn a_lasso_takes_the_place_of_a_storyboard_and_escape_clears_either(cx: &mut TestAppContext) {
        let map = Map::open(cx, &two_topics());
        let bars = |cx: &mut TestAppContext| {
            settle_atlas(cx, map.handle);
            cx.update_window(map.handle, |_, w, _| {
                ["atlas-lasso-bar", "atlas-geodesic-bar"].map(|bar| w.try_find(bar).is_some())
            })
            .unwrap()
        };
        let tell_a_story = |cx: &mut TestAppContext| {
            map.update(cx, |atlas, window, cx| {
                window.focus(&atlas.canvas_focus, cx);
                atlas.trigger_bridge_node(0, cx);
                atlas.trigger_bridge_node(3, cx);
            });
        };
        let escape = |cx: &mut TestAppContext| {
            cx.update_window(map.handle, |_, w, cx| w.press("escape", cx))
                .unwrap();
            cx.run_until_parked();
        };
        tell_a_story(cx);
        assert_eq!(bars(cx), [false, true]);
        map.update(cx, |atlas, _, cx| {
            atlas.apply_lasso_polygon(&AROUND_THE_WHOLE_MAP, cx);
        });
        assert_eq!(bars(cx), [true, false]);
        escape(cx);
        assert_eq!(bars(cx), [false, false]);

        tell_a_story(cx);
        escape(cx);
        assert_eq!(bars(cx), [false, false]);
        let on_the_map = cx
            .update_window(map.handle, |_, w, cx| {
                map.atlas.read(cx).contains_focused(w, cx)
            })
            .unwrap();
        assert!(on_the_map, "Esc went to the sidebar with the trail drawn");
    }

    #[gpui_kit::test]
    fn the_south_pole_clears_the_storyboards_bar(cx: &mut TestAppContext) {
        let map = Map::open(cx, &two_topics());
        let preset = COMPASS_PRESETS[0];
        map.update(cx, |atlas, window, cx| {
            know_axes(atlas, preset);
            atlas.apply_compass_preset(preset, window, cx);
            atlas.trigger_bridge_node(0, cx);
            atlas.trigger_bridge_node(3, cx);
        });
        settle_atlas(cx, map.handle);
        cx.update_window(map.handle, |_, w, _| {
            let pole = w.find("compass-pole-y-neg").bounds();
            let bar = w.find("atlas-geodesic-bar").bounds();
            assert!(pole.bottom() <= bar.top(), "{pole:?} on {bar:?}");
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn a_pinned_axis_is_the_same_in_another_folder(cx: &mut TestAppContext) {
        let map = Map::open(
            cx,
            &[
                ("a/ocean_dawn.txt", axis_vec(0, 10, 0.05)),
                ("b/synth_pad.txt", axis_vec(1, 20, 0.05)),
            ],
        );
        let concept = crate::persist::SavedConcept {
            name: "Heroic".into(),
            weights: axis_vec(1, 20, 0.05),
            ..crate::persist::SavedConcept::default()
        };
        map.update(cx, |atlas, window, cx| {
            atlas.apply_concept_axis(&concept, false, window, cx);
        });
        let pins = |cx: &mut TestAppContext| {
            cx.read_entity(&map.atlas, |atlas, _| atlas.compass.pinned_vectors.clone())
        };
        let pinned = pins(cx);
        assert!(pinned[0].is_some() && pinned[1].is_some());
        click_row(cx, map.handle, &map.view, &map.files.root.join("b"));
        cx.run_until_parked();
        assert_eq!(pins(cx), pinned);
    }

    #[gpui_kit::test]
    fn the_timeline_counts_the_files_shown_and_starts_at_the_end(cx: &mut TestAppContext) {
        let map = Map::open(
            cx,
            &[
                ("a/ocean_dawn.txt", axis_vec(0, 10, 0.05)),
                ("a/ocean_tide.txt", axis_vec(0, 11, 0.06)),
                ("b/synth_pad.txt", axis_vec(1, 20, 0.05)),
            ],
        );
        let date = |days: i8| {
            let local = jiff::civil::date(1970, 1, 1 + days)
                .at(12, 0, 0, 0)
                .to_zoned_datetime(jiff::tz::TimeZone::system())
                .unwrap();
            i64::try_from(local.timestamp().as_nanosecond()).unwrap()
        };
        let date_nodes = |cx: &mut TestAppContext| {
            map.update(cx, |atlas, _, cx| {
                for (day, node) in (1..).zip(&mut Arc::make_mut(&mut atlas.layout).nodes) {
                    node.modified = date(day);
                }
                cx.notify();
            });
        };
        let bar = |cx: &mut TestAppContext| {
            cx.update_window(map.handle, |_, w, cx| {
                w.render_frame(cx);
                let labels = ["atlas-drift-date", "atlas-drift-count"];
                labels.map(|id| w.find(id).label().unwrap().to_owned())
            })
            .unwrap()
        };
        let move_slider = |cx: &mut TestAppContext, share: f32| {
            map.update(cx, |atlas, window, cx| {
                let slider = atlas.drift.slider.clone();
                slider.update(cx, |slider, cx| slider.set_value(share, window, cx));
                cx.notify();
            });
        };
        date_nodes(cx);
        cx.update_window(map.handle, |_, w, cx| {
            w.render_frame(cx);
            w.click("atlas-drift-toggle", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(bar(cx), ["1970-01-04", "3/3"]);
        move_slider(cx, 0.5);
        assert_eq!(bar(cx), ["1970-01-03", "2/3"]);
        let filter = |cx: &mut TestAppContext, text: &str| {
            let state = cx.read_entity(&map.view, |view, _| view.state().clone());
            state.update(cx, |state, cx| state.set_query(text, cx));
            cx.run_until_parked();
        };
        filter(cx, "synth");
        assert_eq!(bar(cx), ["1970-01-03", "0/1"]);
        filter(cx, "");

        click_row(cx, map.handle, &map.view, &map.files.root.join("a"));
        cx.run_until_parked();
        date_nodes(cx);
        map.update(cx, |atlas, _, cx| atlas.toggle_drift(cx));
        assert_eq!(bar(cx), ["1970-01-03", "2/2"]);
    }

    #[gpui_kit::test]
    fn faded_nodes_ignore_pointer_and_keyboard_picks_visible_nodes(cx: &mut TestAppContext) {
        let map = Map::open(
            cx,
            &[
                ("a/ocean_dawn.txt", axis_vec(0, 10, 0.05)),
                ("a/ocean_tide.txt", axis_vec(0, 11, 0.06)),
                ("b/synth_pad.txt", axis_vec(1, 20, 0.05)),
            ],
        );
        cx.update_window(map.handle, |_, w, cx| w.render_frame(cx))
            .unwrap();
        let state = cx.read_entity(&map.view, |v, _| v.state().clone());
        state.update(cx, |s, cx| s.set_query("ocean", cx));
        cx.run_until_parked();
        map.update(cx, |atlas, _, cx| {
            let synth = atlas
                .layout
                .nodes
                .iter()
                .position(|n| n.path.file_name().and_then(|s| s.to_str()) == Some("synth_pad.txt"))
                .unwrap();
            let pos = atlas.layout.nodes[synth].pos;
            let bounds = atlas.last_bounds.get();
            let screen = atlas.camera.world_to_screen(pos, bounds);
            assert_ne!(atlas.hit_test(screen, cx), Some(synth));
            atlas.step_keyboard_selection(true, cx);
            let picked = atlas.selected.expect("selects an active node");
            assert_ne!(picked, synth);
            assert!(atlas.open_selected_by_key(cx));
        });
        cx.run_until_parked();
        assert_eq!(
            cx.read_entity(&state, |s, _| s.stage_view()),
            StageView::FolderFile
        );
    }

    #[gpui_kit::test]
    fn storyboard_gallery_preserves_geodesic_order(cx: &mut TestAppContext) {
        let map = Map::open(
            cx,
            &[
                ("z_last.txt", axis_vec(0, 10, 0.05)),
                ("m_mid.txt", axis_vec(0, 11, 0.4)),
                ("a_first.txt", axis_vec(1, 20, 0.05)),
            ],
        );
        let state = cx.read_entity(&map.view, |v, _| v.state().clone());
        let expected = map.update(cx, |atlas, _, cx| {
            let idx = |name: &str| {
                atlas
                    .layout
                    .nodes
                    .iter()
                    .position(|n| n.path.file_name().and_then(|s| s.to_str()) == Some(name))
                    .unwrap()
            };
            let order = vec![idx("z_last.txt"), idx("m_mid.txt"), idx("a_first.txt")];
            let paths: Vec<std::path::PathBuf> = order
                .iter()
                .map(|&i| atlas.layout.nodes[i].path.clone())
                .collect();
            atlas.geodesic_path = order;
            atlas.open_geodesic_storyboard(cx);
            paths
        });
        cx.run_until_parked();
        let actual: Vec<std::path::PathBuf> = cx.read_entity(&state, |s, _| {
            let tree = s.explorer().unwrap().tree();
            s.gallery_order_live()
                .unwrap()
                .into_iter()
                .map(|h| tree.abs_path(tree.node(h).unwrap()))
                .collect()
        });
        assert_eq!(actual, expected);
    }

    #[gpui_kit::test]
    fn another_folder_shows_none_of_the_last_ones_files_meanwhile(cx: &mut TestAppContext) {
        let map = Map::open(
            cx,
            &[
                ("a/ocean_dawn.txt", axis_vec(0, 10, 0.05)),
                ("a/ocean_tide.txt", axis_vec(0, 11, 0.06)),
                ("b/synth_pad.txt", axis_vec(1, 20, 0.05)),
            ],
        );
        click_row(cx, map.handle, &map.view, &map.files.root.join("b"));
        assert_eq!(map.names(cx), Vec::<String>::new());
        cx.run_until_parked();
        assert_eq!(map.names(cx), ["synth_pad.txt"]);
    }

    #[gpui_kit::test]
    fn the_filter_goes_by_folder_names_too_as_in_the_sidebar(cx: &mut TestAppContext) {
        let map = Map::open(
            cx,
            &[
                ("ocean/dawn.txt", axis_vec(0, 10, 0.05)),
                ("ocean/tide.txt", axis_vec(0, 11, 0.06)),
                ("synth/dawn.txt", axis_vec(1, 20, 0.05)),
            ],
        );
        let mut shown = |text: &str| {
            cx.update_window(map.handle, |_, _, cx| {
                let state = map.view.read(cx).state().clone();
                state.update(cx, |state, cx| state.set_query(text, cx));
            })
            .unwrap();
            cx.run_until_parked();
            map.update(cx, |atlas, _, cx| atlas.shown(cx).nodes.to_vec())
        };
        assert_eq!(shown("ocean"), [true, true, false]);
        assert_eq!(shown("dawn ocean"), [true, false, false]);
        assert_eq!(shown("dawn -ocean"), [false, false, true]);
        assert_eq!(shown(""), [true; 3]);
    }

    fn know_axes(atlas: &mut AtlasView, preset: CompassPreset) {
        let phrases = [preset.x_neg, preset.x_pos, preset.y_neg, preset.y_pos];
        for (phrase, axis) in phrases.into_iter().zip([2, 0, 3, 1]) {
            let vector = axis_vec(axis, 30, 0.).try_into().unwrap();
            atlas.compass.phrase_cache.insert(phrase.to_owned(), vector);
        }
    }

    #[gpui_kit::test]
    fn an_axis_not_given_stays_as_it_was(cx: &mut TestAppContext) {
        let map = Map::open(cx, &two_topics());
        let preset = COMPASS_PRESETS[1];
        map.update(cx, |atlas, window, cx| {
            know_axes(atlas, preset);
            atlas.apply_compass_preset(preset, window, cx);
            atlas.pin_node_as_compass_pole(0, CompassPole::YPos, window, cx);
        });
        let y_axis = |cx: &mut TestAppContext| {
            cx.read_entity(&map.atlas, |atlas, cx| {
                let typed = [2, 3].map(|pole| atlas.compass.inputs[pole].read(cx).value());
                let pinned = atlas.compass.pinned_vectors[3].is_some();
                (typed, atlas.compass.labels[2..].to_vec(), pinned)
            })
        };
        let before = y_axis(cx);
        assert!(before.2);
        map.update(cx, |atlas, window, cx| {
            atlas.set_compass_axes(preset.x_pos, preset.x_neg, None, None, window, cx);
        });
        assert_eq!(y_axis(cx), before);
    }

    #[gpui_kit::test]
    fn an_index_change_leaves_the_compass_view_where_it_was(cx: &mut TestAppContext) {
        let map = Map::open(cx, &two_topics());
        let preset = COMPASS_PRESETS[0];
        map.update(cx, |atlas, window, cx| {
            know_axes(atlas, preset);
            atlas.apply_compass_preset(preset, window, cx);
            atlas.zoom_in(cx);
        });
        let camera = |cx: &mut TestAppContext| cx.read_entity(&map.atlas, |a, _| a.camera);
        let zoomed = camera(cx);
        assert!(zoomed.zoom > 1.);
        map.update(cx, |atlas, _, cx| atlas.invalidate_index(cx));
        assert_eq!(camera(cx), zoomed);
    }

    #[gpui_kit::test]
    fn a_release_whose_press_began_elsewhere_changes_nothing(cx: &mut TestAppContext) {
        let map = Map::open(cx, &two_topics());
        map.update(cx, |atlas, _, cx| atlas.select_node(Some(0), false, cx));
        settle_atlas(cx, map.handle);
        cx.update_window(map.handle, |_, w, cx| {
            let canvas = w.find("atlas-canvas").bounds();
            let release = MouseUpEvent {
                button: MouseButton::Left,
                position: canvas.origin + point(px(200.), canvas.size.height - px(4.)),
                modifiers: Modifiers::default(),
                click_count: 1,
            };
            w.dispatch_event(release.to_platform_input(), cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(cx.read_entity(&map.atlas, |a, _| a.selected), Some(0));
    }

    #[gpui_kit::test]
    fn topics_are_named_on_the_first_frame(cx: &mut TestAppContext) {
        let map = Map::open(cx, &two_topics());
        cx.update_window(map.handle, |_, w, cx| {
            map.atlas.update(cx, |atlas, cx| {
                assert_eq!(atlas.layout.clusters.len(), 2);
                // As before anything was drawn.
                atlas.last_bounds.set(Bounds::default());
                cx.notify();
            });
            w.render_frame(cx);
            assert!(w.find(("atlas-cluster-label", 0usize)).visible());
        })
        .unwrap();
    }
}

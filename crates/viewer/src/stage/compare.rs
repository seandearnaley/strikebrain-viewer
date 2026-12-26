use std::cell::Cell;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use explorer::{HEAD_LEN, Viewer, format_size, viewer_for};
use gpui_kit::assets::IconName as Icons;
use gpui_kit::component::button::{Button, ButtonCustomVariant, ButtonGroup, ButtonVariants};
use gpui_kit::component::{ActiveTheme as _, Icon, Selectable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, AppContext as _, Context, CursorStyle, Entity, FocusHandle, FontWeight,
    InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ObjectFit, ParentElement as _, Pixels, Point, Render,
    RenderImage, Role, ScrollEvent, SharedString, Size, StatefulInteractiveElement as _,
    Styled as _, StyledImage as _, Subscription, SvgRenderer, TestSupportExt as _, Window,
    container_query, div, img, point, prelude::FluentBuilder as _, px,
};

use crate::audio::decode::{AudioMetadata, format_duration_ms, probe_audio_metadata};
use crate::audio::{AudioEngine, Audition, waveform_thumbnail_cached};
use crate::explorer_panel::grouped;
use crate::file_ops::display_name;
use crate::state::{AppState, FileOpRequest};
use crate::theme::TABULAR_FIGURES;
use crate::video::decode::probe_video_metadata;
use crate::video::thumb::video_poster_cached;

use super::Load;
use super::gallery::disk_cache::DiskCache;
use super::load::{Stamp, decode as decode_text, open_regular};
use super::picture::{self, Picture};

pub(crate) const MAX_COMPARE_PANES: usize = 4;
const TEXT_PREVIEW_BYTES: usize = 4_096;
const TEXT_PREVIEW_LINES: usize = 24;
const PANE_LABELS: [&str; MAX_COMPARE_PANES] = ["A", "B", "C", "D"];
const ZOOM_STEP: f32 = 1.25;
const MIN_ZOOM: f32 = 0.25;
const MAX_ZOOM: f32 = 8.0;

#[derive(Clone, Debug)]
enum CompareContent {
    Loading,
    Image {
        picture: Picture,
        dims: (u32, u32),
    },
    Audio {
        waveform: Option<Arc<RenderImage>>,
        meta: AudioMetadata,
    },
    Video {
        poster: Option<Arc<RenderImage>>,
        meta: SharedString,
    },
    Text {
        excerpt: SharedString,
    },
    Other,
}

#[derive(Clone, Copy, Debug, Default)]
struct PaneMetrics {
    excess_x: f32,
    excess_y: f32,
    fit_zoom: f32,
}

#[derive(Clone, Debug)]
struct ComparePane {
    path: PathBuf,
    name: SharedString,
    size: u64,
    zoom: f32,
    pan: Point<f32>,
    metrics: Rc<Cell<PaneMetrics>>,
    content: CompareContent,
}

impl ComparePane {
    fn new(path: PathBuf, size: u64) -> Self {
        let name: SharedString = display_name(&path).into();
        Self {
            path,
            name,
            size,
            zoom: 0.0,
            pan: point(0.0, 0.0),
            metrics: Rc::new(Cell::new(PaneMetrics::default())),
            content: CompareContent::Loading,
        }
    }

    fn specs_label(&self) -> String {
        let size_str = format_size(self.size);
        match &self.content {
            CompareContent::Image { dims: (w, h), .. } if *w > 0 && *h > 0 => {
                format!("{w} × {h} · {size_str}")
            }
            CompareContent::Audio { meta, .. } => {
                let mut parts = Vec::with_capacity(4);
                if meta.duration_ms > 0 {
                    parts.push(format_duration_ms(meta.duration_ms, false));
                }
                let rate = meta.sample_rate_label();
                if !rate.is_empty() {
                    parts.push(rate);
                }
                if let Some(bpm) = meta.bpm {
                    parts.push(format!("{bpm} BPM"));
                }
                if self.size > 0 {
                    parts.push(size_str);
                }
                parts.join(" · ")
            }
            CompareContent::Video { meta, .. } if !meta.is_empty() => {
                if self.size > 0 {
                    format!("{meta} · {size_str}")
                } else {
                    meta.to_string()
                }
            }
            _ => size_str,
        }
    }

    const fn is_image(&self) -> bool {
        matches!(self.content, CompareContent::Image { .. })
    }

    const fn is_audio(&self) -> bool {
        matches!(self.content, CompareContent::Audio { .. })
    }
}

#[derive(Clone, Copy, Debug)]
struct DragState {
    pane_ix: usize,
    start_pos: Point<Pixels>,
    start_pan: Point<f32>,
}

pub(crate) struct CompareView {
    state: Entity<AppState>,
    focus_handle: FocusHandle,
    audio_engine: AudioEngine,
    audition: Audition,
    disk_cache: Option<Arc<DiskCache>>,
    svg: SvgRenderer,
    panes: Vec<ComparePane>,
    total_selected: usize,
    active: usize,
    zoom: f32,
    pan: Point<f32>,
    sync_zoom: bool,
    drag: Option<DragState>,
    generation: u64,
    loads: Vec<Load>,
    _observe: Subscription,
}

impl std::fmt::Debug for CompareView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompareView")
            .field("panes", &self.panes.len())
            .field("active", &self.active)
            .field("zoom", &self.zoom)
            .field("sync_zoom", &self.sync_zoom)
            .finish_non_exhaustive()
    }
}

impl CompareView {
    pub(crate) fn new(
        state: Entity<AppState>,
        audio_engine: AudioEngine,
        disk_cache: Option<Arc<DiskCache>>,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.on_release(|this, cx| {
            release_pane_images(this.panes.drain(..), cx);
        })
        .detach();
        let observe = cx.observe(&state, |this, _, cx| this.sync_from_state(cx));
        let focus_handle = cx.focus_handle();
        let svg = cx.svg_renderer();
        let audition = Audition::new(audio_engine.clone());
        let mut view = Self {
            state,
            focus_handle,
            audio_engine,
            audition,
            disk_cache,
            svg,
            panes: Vec::new(),
            total_selected: 0,
            active: 0,
            zoom: 0.0,
            pan: point(0.0, 0.0),
            sync_zoom: true,
            drag: None,
            generation: 0,
            loads: Vec::new(),
            _observe: observe,
        };
        view.sync_from_state(cx);
        view
    }

    pub(crate) fn focus_handle(&self) -> FocusHandle {
        self.focus_handle.clone()
    }

    pub(crate) fn active_path(&self) -> Option<PathBuf> {
        self.panes.get(self.active).map(|pane| pane.path.clone())
    }

    pub(crate) fn release_handles_for(&mut self, paths: &[PathBuf]) {
        if let Some(playing) = self.audio_engine.snapshot().path
            && paths
                .iter()
                .any(|p| playing.as_ref() == p.as_path() || playing.starts_with(p))
        {
            self.audition.stop();
        }
    }

    fn zoom_bounds(&self) -> (f32, f32) {
        let fit = self
            .panes
            .get(self.active)
            .map_or(MIN_ZOOM, |p| p.metrics.get().fit_zoom);
        let min_zoom = if fit > 0.0 {
            fit.min(MIN_ZOOM)
        } else {
            MIN_ZOOM
        };
        (min_zoom, fit.max(MAX_ZOOM))
    }

    pub(crate) fn zoom_in(&mut self, cx: &mut Context<Self>) {
        let current = self.effective_zoom(self.active);
        let (min_zoom, max_zoom) = self.zoom_bounds();
        let base = if current <= 0.0 {
            let fit = self
                .panes
                .get(self.active)
                .map_or(1.0, |p| p.metrics.get().fit_zoom);
            if fit > 0.0 { fit } else { 1.0 }
        } else {
            current
        };
        let next = (base * ZOOM_STEP).clamp(min_zoom, max_zoom);
        self.set_zoom(next, cx);
    }

    pub(crate) fn zoom_out(&mut self, cx: &mut Context<Self>) {
        let current = self.effective_zoom(self.active);
        if current <= 0.0 {
            return;
        }
        let (min_zoom, _) = self.zoom_bounds();
        let next = current / ZOOM_STEP;
        if next < min_zoom {
            self.zoom_reset(cx);
        } else {
            self.set_zoom(next, cx);
        }
    }

    pub(crate) fn zoom_reset(&mut self, cx: &mut Context<Self>) {
        self.set_zoom(0.0, cx);
    }

    fn set_zoom(&mut self, next: f32, cx: &mut Context<Self>) {
        let (min_zoom, max_zoom) = self.zoom_bounds();
        let clamped = if next <= 0.0 {
            0.0
        } else {
            next.clamp(min_zoom, max_zoom)
        };
        if self.sync_zoom {
            self.zoom = clamped;
            if clamped <= 0.0 {
                self.pan = point(0.0, 0.0);
            }
            for pane in &mut self.panes {
                pane.zoom = clamped;
                if clamped <= 0.0 {
                    pane.pan = point(0.0, 0.0);
                }
            }
        } else if let Some(pane) = self.panes.get_mut(self.active) {
            pane.zoom = clamped;
            if clamped <= 0.0 {
                pane.pan = point(0.0, 0.0);
            }
        }
        cx.notify();
    }

    fn effective_zoom(&self, pane_ix: usize) -> f32 {
        if self.sync_zoom {
            self.zoom
        } else {
            self.panes.get(pane_ix).map_or(0.0, |p| p.zoom)
        }
    }

    fn effective_pan(&self, pane_ix: usize) -> Point<f32> {
        if self.sync_zoom {
            self.pan
        } else {
            self.panes
                .get(pane_ix)
                .map_or_else(|| point(0.0, 0.0), |p| p.pan)
        }
    }

    fn sync_from_state(&mut self, cx: &mut Context<Self>) {
        let (items, total) = {
            let state = self.state.read(cx);
            (state.compare_items().to_vec(), state.compare_total())
        };
        if items.len() < 2 {
            if !self.panes.is_empty() {
                self.clear_panes(cx);
                cx.notify();
            }
            return;
        }
        let same = self.panes.len() == items.len()
            && self
                .panes
                .iter()
                .zip(&items)
                .all(|(pane, path)| pane.path == *path);
        self.total_selected = total;
        if same {
            return;
        }

        let mut existing: std::collections::HashMap<PathBuf, ComparePane> = self
            .panes
            .drain(..)
            .map(|pane| (pane.path.clone(), pane))
            .collect();
        self.loads.clear();
        self.drag = None;
        self.generation += 1;
        let generation = self.generation;

        let mut to_load = Vec::new();
        let sizes: Vec<u64> = {
            let state = self.state.read(cx);
            let tree = state.explorer().map(explorer::Explorer::tree);
            items
                .iter()
                .map(|path| {
                    tree.and_then(|t| t.find_abs(path).and_then(|id| t.size(id)))
                        .unwrap_or(0)
                })
                .collect()
        };
        for (ix, (path, size)) in items.into_iter().zip(sizes).enumerate() {
            if let Some(pane) = existing.remove(&path) {
                if matches!(pane.content, CompareContent::Loading) {
                    to_load.push((ix, pane.path.clone()));
                }
                self.panes.push(pane);
            } else {
                to_load.push((ix, path.clone()));
                self.panes.push(ComparePane::new(path, size));
            }
        }
        release_pane_images(existing.into_values(), cx);
        if self.active >= self.panes.len() {
            self.active = self.panes.len().saturating_sub(1);
        }
        if self.panes.iter().all(|p| !p.is_audio()) {
            self.audition.stop();
        }
        for (ix, path) in to_load {
            self.spawn_pane_load(generation, ix, path, cx);
        }
        cx.notify();
    }

    fn clear_panes(&mut self, cx: &mut Context<Self>) {
        self.audition.stop();
        self.loads.clear();
        release_pane_images(self.panes.drain(..), cx);
        self.total_selected = 0;
        self.active = 0;
        self.zoom = 0.0;
        self.pan = point(0.0, 0.0);
        self.drag = None;
        cx.notify();
    }

    fn spawn_pane_load(
        &mut self,
        generation: u64,
        ix: usize,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let stop_check = Arc::clone(&stop);
        let svg = self.svg.clone();
        let disk_cache = self.disk_cache.clone();
        let task = cx.spawn(async move |this, cx| {
            let (loaded_size, loaded) = cx
                .background_spawn(async move {
                    load_pane_content(&path, &svg, disk_cache.as_deref(), &stop_bg)
                })
                .await;
            if stop_check.load(Ordering::Relaxed) {
                return Ok(());
            }
            let _alive = this.update(cx, |this, cx| {
                if this.generation != generation {
                    drop_content_images(loaded, cx);
                    return;
                }
                if let Some(pane) = this.panes.get_mut(ix) {
                    if let Some(size) = loaded_size {
                        pane.size = size;
                    }
                    let old = std::mem::replace(&mut pane.content, loaded);
                    drop_content_images(old, cx);
                    cx.notify();
                } else {
                    drop_content_images(loaded, cx);
                }
            });
            Ok(())
        });
        self.loads.push(Load { _task: task, stop });
    }

    fn select_pane(&mut self, ix: usize, play_if_audio: bool, cx: &mut Context<Self>) {
        if ix >= self.panes.len() {
            return;
        }
        self.active = ix;
        if play_if_audio && self.panes[ix].is_audio() {
            let path: Arc<Path> = self.panes[ix].path.as_path().into();
            self.audition.play(
                path,
                0,
                Duration::ZERO,
                |view: &mut Self| &mut view.audition,
                cx,
            );
        }
        cx.notify();
    }

    pub(crate) fn focus_previous(&mut self, cx: &mut Context<Self>) {
        if self.active > 0 {
            self.select_pane(self.active - 1, false, cx);
        }
    }

    pub(crate) fn focus_next(&mut self, cx: &mut Context<Self>) {
        if self.active + 1 < self.panes.len() {
            self.select_pane(self.active + 1, false, cx);
        }
    }

    pub(crate) fn toggle_active_audio(&mut self, cx: &mut Context<Self>) {
        self.toggle_audio_pane(self.active, cx);
    }

    fn toggle_audio_pane(&mut self, ix: usize, cx: &mut Context<Self>) {
        if let Some(pane) = self.panes.get(ix)
            && pane.is_audio()
        {
            self.active = ix;
            let path: Arc<Path> = pane.path.as_path().into();
            self.audition
                .toggle(path, 0, |view: &mut Self| &mut view.audition, cx);
            cx.notify();
        }
    }

    fn handle_key_down(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        if event.keystroke.modifiers.modified() {
            return;
        }
        match event.keystroke.key.as_str() {
            "1" => {
                self.select_pane(0, true, cx);
                cx.stop_propagation();
            }
            "2" => {
                self.select_pane(1, true, cx);
                cx.stop_propagation();
            }
            "3" => {
                self.select_pane(2, true, cx);
                cx.stop_propagation();
            }
            "4" => {
                self.select_pane(3, true, cx);
                cx.stop_propagation();
            }
            _ => {}
        }
    }

    fn toggle_sync_zoom(&mut self, cx: &mut Context<Self>) {
        self.sync_zoom = !self.sync_zoom;
        if self.sync_zoom {
            let zoom = self.panes.get(self.active).map_or(0.0, |p| p.zoom);
            let pan = self
                .panes
                .get(self.active)
                .map_or_else(|| point(0.0, 0.0), |p| p.pan);
            self.zoom = zoom;
            self.pan = pan;
            for pane in &mut self.panes {
                pane.zoom = zoom;
                pane.pan = pan;
            }
        }
        cx.notify();
    }

    fn render_zoom_controls(&self, cx: &Context<Self>) -> AnyElement {
        let active_zoom = self.effective_zoom(self.active);
        let presets = [
            (0.0_f32, "Fit"),
            (1.0, "100%"),
            (2.0, "200%"),
            (4.0, "400%"),
        ];
        let buttons = presets.into_iter().enumerate().map(|(ix, (level, label))| {
            let selected = if level <= 0.0 {
                active_zoom <= 0.0
            } else {
                (active_zoom - level).abs() < 0.05
            };
            Button::new(("compare-zoom", ix))
                .label(label)
                .font_features(TABULAR_FIGURES.clone())
                .selected(selected)
                .on_click(cx.listener(move |this, _, _, cx| this.set_zoom(level, cx)))
        });
        h_flex()
            .items_center()
            .gap_2()
            .child(
                ButtonGroup::new("compare-zoom-presets")
                    .xsmall()
                    .compact()
                    .children(buttons),
            )
            .child(
                Button::new("compare-sync-toggle")
                    .xsmall()
                    .when(self.sync_zoom, ButtonVariants::primary)
                    .outline()
                    .selected(self.sync_zoom)
                    .toggled(self.sync_zoom)
                    .icon(Icons::Link2)
                    .label("Sync")
                    .tooltip("Synchronize zoom and pan across panes")
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_sync_zoom(cx))),
            )
            .into_any_element()
    }

    fn render_toolbar(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let has_images = self.panes.iter().any(ComparePane::is_image);
        let summary = if self.total_selected > self.panes.len() {
            format!(
                "Comparing {} of {} checked",
                self.panes.len(),
                grouped(self.total_selected)
            )
        } else {
            format!("Comparing {} files", self.panes.len())
        };
        let zoom_controls = has_images.then(|| self.render_zoom_controls(cx));

        h_flex()
            .id("compare-toolbar")
            .test_support()
            .flex_shrink_0()
            .h_10()
            .w_full()
            .px_3()
            .border_b_1()
            .border_color(theme.border)
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .id("compare-summary")
                    .test_support()
                    .role(Role::Status)
                    .aria_label(summary.clone())
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .font_features(TABULAR_FIGURES.clone())
                    .text_color(theme.muted_foreground)
                    .child(summary),
            )
            .children(zoom_controls)
            .child(
                Button::new("compare-done")
                    .xsmall()
                    .outline()
                    .label("Done")
                    .tooltip("Exit Compare")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.audition.stop();
                        this.state.update(cx, AppState::close_compare);
                    })),
            )
            .into_any_element()
    }

    fn render_pane_actions(ix: usize, path: &Path, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let open_path = path.to_path_buf();
        let move_path = path.to_path_buf();
        let trash_path = path.to_path_buf();
        h_flex()
            .flex_shrink_0()
            .items_center()
            .gap_0p5()
            .child(
                Button::new(("compare-open", ix))
                    .xsmall()
                    .ghost()
                    .icon(Icons::Maximize2)
                    .accessibility_label("Open")
                    .tooltip("Open")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.audition.stop();
                        this.state.update(cx, |s, cx| {
                            s.open_compare_winner(&open_path, cx);
                        });
                    })),
            )
            .child(
                Button::new(("compare-move", ix))
                    .xsmall()
                    .ghost()
                    .icon(Icons::FolderInput)
                    .accessibility_label("Move to…")
                    .tooltip("Move to…")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.state.update(cx, |_, cx| {
                            AppState::request_file_op(
                                FileOpRequest::MoveTo(vec![move_path.clone()]),
                                cx,
                            );
                        });
                    })),
            )
            .child({
                let trash_style = ButtonCustomVariant::new(cx)
                    .color(theme.transparent)
                    .foreground(theme.secondary_foreground)
                    .hover_foreground(theme.danger)
                    .hover(theme.danger.opacity(0.12))
                    .active(theme.danger.opacity(0.2));
                Button::new(("compare-trash", ix))
                    .xsmall()
                    .custom(trash_style)
                    .icon(Icons::Trash)
                    .accessibility_label("Move to Trash")
                    .tooltip("Move to Trash")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.state.update(cx, |_, cx| {
                            AppState::request_file_op(
                                FileOpRequest::Trash(vec![trash_path.clone()]),
                                cx,
                            );
                        });
                    }))
            })
            .into_any_element()
    }

    fn render_pane_header(
        &self,
        ix: usize,
        active: bool,
        letter: &str,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let pane = &self.panes[ix];
        let specs = pane.specs_label();

        let badge = div()
            .flex_shrink_0()
            .px_1p5()
            .py(px(1.))
            .rounded(theme.radius)
            .text_xs()
            .font_weight(FontWeight::SEMIBOLD)
            .when(active, |el| {
                el.bg(theme.primary).text_color(theme.primary_foreground)
            })
            .when(!active, |el| {
                el.bg(theme.secondary).text_color(theme.muted_foreground)
            })
            .child(letter.to_string());

        h_flex()
            .flex_shrink_0()
            .h_9()
            .w_full()
            .px_2p5()
            .gap_2()
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.secondary)
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .child(badge)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .truncate()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.foreground)
                                    .child(pane.name.clone()),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_xs()
                                    .font_features(TABULAR_FIGURES.clone())
                                    .text_color(theme.muted_foreground)
                                    .child(specs),
                            ),
                    ),
            )
            .child(Self::render_pane_actions(ix, &pane.path, cx))
            .into_any_element()
    }

    fn render_pane(&self, ix: usize, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let pane = &self.panes[ix];
        let active = ix == self.active;
        let letter = PANE_LABELS[ix.min(MAX_COMPARE_PANES - 1)];
        let header = self.render_pane_header(ix, active, letter, cx);
        let body = self.render_pane_body(ix, cx);
        let aria: SharedString = format!("Pane {letter} · {}", pane.name).into();

        v_flex()
            .id(("compare-pane", ix))
            .test_support()
            .role(Role::Group)
            .aria_label(aria)
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .rounded(theme.radius_lg)
            .overflow_hidden()
            .border_1()
            .border_color(if active { theme.primary } else { theme.border })
            .bg(theme.background)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    this.select_pane(ix, false, cx);
                }),
            )
            .child(header)
            .child(body)
            .into_any_element()
    }

    fn render_pane_body(&self, ix: usize, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let pane = &self.panes[ix];
        match &pane.content {
            CompareContent::Loading => div()
                .flex_1()
                .min_h_0()
                .w_full()
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("Loading…")
                .into_any_element(),
            CompareContent::Image { picture, dims } => {
                self.render_image_pane(ix, picture.clone(), *dims, cx)
            }
            CompareContent::Audio { waveform, meta } => {
                self.render_audio_pane(ix, waveform.clone(), meta, cx)
            }
            CompareContent::Video { poster, .. } => div()
                .flex_1()
                .min_h_0()
                .w_full()
                .p_3()
                .flex()
                .items_center()
                .justify_center()
                .children(poster.clone().map(|image| {
                    img(image)
                        .size_full()
                        .object_fit(ObjectFit::Contain)
                        .rounded(theme.radius)
                }))
                .when(poster.is_none(), |el| {
                    el.child(
                        Icon::new(Icons::Film)
                            .large()
                            .text_color(theme.muted_foreground),
                    )
                })
                .into_any_element(),
            CompareContent::Text { excerpt } => div()
                .flex_1()
                .min_h_0()
                .w_full()
                .p_3()
                .overflow_hidden()
                .font_family(theme.mono_font_family.clone())
                .text_xs()
                .text_color(theme.foreground)
                .child(excerpt.clone())
                .into_any_element(),
            CompareContent::Other => v_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .items_center()
                .justify_center()
                .gap_1()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(pane.name.clone())
                .child(
                    div()
                        .font_features(TABULAR_FIGURES.clone())
                        .child(format_size(pane.size)),
                )
                .into_any_element(),
        }
    }

    fn handle_image_drag(&mut self, ix: usize, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        if event.pressed_button != Some(MouseButton::Left) {
            if self.drag.take().is_some() {
                cx.notify();
            }
            return;
        }
        let Some(drag) = self.drag else {
            return;
        };
        if drag.pane_ix != ix || self.effective_zoom(ix) <= 0.0 {
            self.drag = None;
            cx.notify();
            return;
        }
        let metrics = self
            .panes
            .get(ix)
            .map_or_else(PaneMetrics::default, |p| p.metrics.get());
        let dx = if metrics.excess_x > 0.0 {
            f32::from(event.position.x - drag.start_pos.x) / metrics.excess_x
        } else {
            0.0
        };
        let dy = if metrics.excess_y > 0.0 {
            f32::from(event.position.y - drag.start_pos.y) / metrics.excess_y
        } else {
            0.0
        };
        let next = point(
            (drag.start_pan.x + dx).clamp(-1.0, 1.0),
            (drag.start_pan.y + dy).clamp(-1.0, 1.0),
        );
        if self.sync_zoom {
            self.pan = next;
            for pane in &mut self.panes {
                pane.pan = next;
            }
        } else if let Some(pane) = self.panes.get_mut(ix) {
            pane.pan = next;
        }
        cx.notify();
    }

    fn render_image_pane(
        &self,
        ix: usize,
        picture: Picture,
        dims: (u32, u32),
        cx: &Context<Self>,
    ) -> AnyElement {
        let zoom = self.effective_zoom(ix);
        let pan = self.effective_pan(ix);
        let metrics = Rc::clone(&self.panes[ix].metrics);
        let current_metrics = metrics.get();
        let can_pan =
            zoom > 0.0 && (current_metrics.excess_x > 0.0 || current_metrics.excess_y > 0.0);
        let dragging = self.drag.is_some_and(|d| d.pane_ix == ix);
        #[expect(
            clippy::cast_precision_loss,
            reason = "image dimensions are pixel extents for layout sizing"
        )]
        let (nat_w, nat_h) = (dims.0.max(1) as f32, dims.1.max(1) as f32);

        div()
            .id(("compare-image-viewport", ix))
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_hidden()
            .when(dragging, |el| el.cursor(CursorStyle::ClosedHand))
            .when(!dragging && can_pan, |el| el.cursor(CursorStyle::OpenHand))
            .on_scroll(cx.listener(move |this, event: &ScrollEvent, _, cx| {
                this.active = ix;
                let delta = event.delta.pixel_delta(px(32.)).y;
                if delta == px(0.) {
                    return;
                }
                let factor = 2_f32.powf(delta / px(128.));
                let current = this.effective_zoom(ix);
                let fit = this.panes.get(ix).map_or(1.0, |p| p.metrics.get().fit_zoom);
                let base = if current <= 0.0 {
                    if fit > 0.0 { fit } else { 1.0 }
                } else {
                    current
                };
                let min_zoom = if fit > 0.0 {
                    fit.min(MIN_ZOOM)
                } else {
                    MIN_ZOOM
                };
                let next = base * factor;
                if delta < px(0.) && (current <= 0.0 || next < min_zoom) {
                    if current > 0.0 {
                        this.zoom_reset(cx);
                    }
                } else {
                    this.set_zoom(next, cx);
                }
                cx.stop_propagation();
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    this.active = ix;
                    if event.click_count >= 2 {
                        let next = if this.effective_zoom(ix) <= 0.0 {
                            2.0
                        } else {
                            0.0
                        };
                        this.set_zoom(next, cx);
                        return;
                    }
                    let m = this
                        .panes
                        .get(ix)
                        .map_or_else(PaneMetrics::default, |p| p.metrics.get());
                    if this.effective_zoom(ix) > 0.0 && (m.excess_x > 0.0 || m.excess_y > 0.0) {
                        let start_pan = this.effective_pan(ix);
                        this.drag = Some(DragState {
                            pane_ix: ix,
                            start_pos: event.position,
                            start_pan,
                        });
                    }
                    cx.notify();
                }),
            )
            .on_mouse_move(cx.listener(move |this, event: &MouseMoveEvent, _, cx| {
                this.handle_image_drag(ix, event, cx);
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _, cx| {
                    if this.drag.take().is_some() {
                        cx.notify();
                    }
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _, cx| {
                    if this.drag.take().is_some() {
                        cx.notify();
                    }
                }),
            )
            .child(render_zoomed_image(
                picture, nat_w, nat_h, zoom, pan, metrics,
            ))
            .into_any_element()
    }

    fn render_audio_pane(
        &self,
        ix: usize,
        waveform: Option<Arc<RenderImage>>,
        meta: &AudioMetadata,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let path = &self.panes[ix].path;
        let playing = self.audio_engine.is_playing_path(path);
        let letter = PANE_LABELS[ix.min(MAX_COMPARE_PANES - 1)];
        let has_waveform = waveform.is_some();
        let mut detail_parts = Vec::with_capacity(3);
        if meta.duration_ms > 0 {
            detail_parts.push(format_duration_ms(meta.duration_ms, false));
        }
        let rate = meta.sample_rate_label();
        if !rate.is_empty() {
            detail_parts.push(rate);
        }
        let channels = meta.channel_label();
        if !channels.is_empty() {
            detail_parts.push(channels);
        }
        let detail = detail_parts.join(" · ");

        v_flex()
            .id(("compare-audio-pane", ix))
            .flex_1()
            .min_h_0()
            .w_full()
            .p_4()
            .gap_3()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.toggle_audio_pane(ix, cx);
            }))
            .child(
                div()
                    .w_full()
                    .h(px(120.))
                    .rounded(theme.radius_lg)
                    .bg(theme.secondary)
                    .border_1()
                    .border_color(if playing { theme.primary } else { theme.border })
                    .overflow_hidden()
                    .flex()
                    .items_center()
                    .justify_center()
                    .children(
                        waveform
                            .map(|wave| img(wave).size_full().object_fit(ObjectFit::Fill).p_2()),
                    )
                    .when(!has_waveform, |el| {
                        el.child(
                            Icon::new(Icons::AudioWaveform)
                                .large()
                                .text_color(theme.muted_foreground),
                        )
                    }),
            )
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new(("compare-play", ix))
                            .small()
                            .when(playing, ButtonVariants::primary)
                            .when(!playing, Button::outline)
                            .icon(if playing { Icons::Pause } else { Icons::Play })
                            .label(if playing {
                                format!("Playing {letter}")
                            } else {
                                format!("Play {letter}")
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.toggle_audio_pane(ix, cx);
                            })),
                    )
                    .when(!detail.is_empty(), |row| {
                        row.child(
                            div()
                                .text_xs()
                                .font_features(TABULAR_FIGURES.clone())
                                .text_color(theme.muted_foreground)
                                .child(detail),
                        )
                    }),
            )
            .into_any_element()
    }
}

impl Render for CompareView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let toolbar = self.render_toolbar(cx);
        let grid: AnyElement = match self.panes.len() {
            0 => div().flex_1().into_any_element(),
            1..=3 => h_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .p_2()
                .gap_2()
                .children((0..self.panes.len()).map(|ix| self.render_pane(ix, cx)))
                .into_any_element(),
            _ => v_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .p_2()
                .gap_2()
                .child(
                    h_flex()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .gap_2()
                        .child(self.render_pane(0, cx))
                        .child(self.render_pane(1, cx)),
                )
                .child(
                    h_flex()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .gap_2()
                        .child(self.render_pane(2, cx))
                        .child(self.render_pane(3, cx)),
                )
                .into_any_element(),
        };

        v_flex()
            .id("stage-compare")
            .test_support()
            .track_focus(&self.focus_handle)
            .size_full()
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                this.handle_key_down(event, cx);
            }))
            .child(toolbar)
            .child(grid)
    }
}

fn drop_content_images(content: CompareContent, cx: &mut gpui_kit::App) {
    match content {
        CompareContent::Image { picture, .. } => cx.drop_image(picture.image, None),
        CompareContent::Audio {
            waveform: Some(image),
            ..
        }
        | CompareContent::Video {
            poster: Some(image),
            ..
        } => cx.drop_image(image, None),
        CompareContent::Loading
        | CompareContent::Audio { waveform: None, .. }
        | CompareContent::Video { poster: None, .. }
        | CompareContent::Text { .. }
        | CompareContent::Other => {}
    }
}

fn release_pane_images(panes: impl IntoIterator<Item = ComparePane>, cx: &mut gpui_kit::App) {
    for pane in panes {
        drop_content_images(pane.content, cx);
    }
}

fn load_pane_content(
    path: &Path,
    svg: &SvgRenderer,
    disk_cache: Option<&DiskCache>,
    stop: &AtomicBool,
) -> (Option<u64>, CompareContent) {
    if stop.load(Ordering::Relaxed) {
        return (None, CompareContent::Other);
    }
    let Ok(Some((mut file, meta))) = open_regular(path) else {
        return (None, CompareContent::Other);
    };
    let size = Some(meta.len());
    let name = display_name(path);
    let mut head = Vec::with_capacity(HEAD_LEN);
    let _read = file.by_ref().take(HEAD_LEN as u64).read_to_end(&mut head);
    let content = match viewer_for(&name, &head) {
        Viewer::Image => match picture::read(path, svg) {
            Ok(pic) => {
                let sz = pic.size();
                let dims = (
                    u32::try_from(sz.width.0.max(0)).unwrap_or(0),
                    u32::try_from(sz.height.0.max(0)).unwrap_or(0),
                );
                CompareContent::Image { picture: pic, dims }
            }
            Err(_) => CompareContent::Other,
        },
        Viewer::Audio => {
            let stamp = Stamp::of(&meta);
            if let Some((waveform, audio_meta)) =
                waveform_thumbnail_cached(path, stamp, (640, 160), disk_cache, stop)
            {
                CompareContent::Audio {
                    waveform: Some(waveform),
                    meta: audio_meta,
                }
            } else if let Ok(audio_meta) = probe_audio_metadata(path) {
                CompareContent::Audio {
                    waveform: None,
                    meta: audio_meta,
                }
            } else {
                CompareContent::Other
            }
        }
        Viewer::Video => {
            let stamp = Stamp::of(&meta);
            let poster = video_poster_cached(path, stamp, (480, 270), disk_cache, stop)
                .and_then(|strip| strip.frames.into_iter().next());
            let label = probe_video_metadata(path, stop)
                .map_or_default(|m| {
                    let res = m.resolution_label();
                    let dur = format_duration_ms(m.duration_ms, false);
                    if res.is_empty() {
                        dur
                    } else {
                        format!("{res} · {dur}")
                    }
                })
                .into();
            CompareContent::Video {
                poster,
                meta: label,
            }
        }
        Viewer::Code | Viewer::Markdown => {
            let limit = TEXT_PREVIEW_BYTES.saturating_sub(head.len());
            if limit > 0 {
                let _more = file.take(limit as u64).read_to_end(&mut head);
            }
            let text = decode_text(head);
            let excerpt: String = text
                .lines()
                .take(TEXT_PREVIEW_LINES)
                .collect::<Vec<_>>()
                .join("\n");
            CompareContent::Text {
                excerpt: excerpt.into(),
            }
        }
        Viewer::Pdf | Viewer::Unsupported => CompareContent::Other,
    };
    (size, content)
}

fn render_zoomed_image(
    picture: Picture,
    nat_w: f32,
    nat_h: f32,
    zoom: f32,
    pan: Point<f32>,
    metrics: Rc<Cell<PaneMetrics>>,
) -> AnyElement {
    container_query(move |size: Size<Pixels>, window, _| {
        let image = Arc::clone(&picture.image);
        let density = window.scale_factor().max(1.0);
        let logical_w = (nat_w / density).max(1.0);
        let logical_h = (nat_h / density).max(1.0);
        let vp_w = f32::from(size.width).max(1.0);
        let vp_h = f32::from(size.height).max(1.0);
        let fit_zoom = (((vp_w - 16.0).max(1.0) / logical_w)
            .min((vp_h - 16.0).max(1.0) / logical_h))
        .min(density);
        if zoom <= 0.0 {
            metrics.set(PaneMetrics {
                excess_x: 0.0,
                excess_y: 0.0,
                fit_zoom,
            });
            let draw_w = logical_w * fit_zoom;
            let draw_h = logical_h * fit_zoom;
            return div()
                .size_full()
                .p_2()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    img(image)
                        .w(px(draw_w))
                        .h(px(draw_h))
                        .object_fit(ObjectFit::Contain),
                )
                .into_any_element();
        }
        let draw_w = logical_w * zoom;
        let draw_h = logical_h * zoom;
        let excess_x = ((draw_w - vp_w) * 0.5).max(0.0);
        let excess_y = ((draw_h - vp_h) * 0.5).max(0.0);
        metrics.set(PaneMetrics {
            excess_x,
            excess_y,
            fit_zoom,
        });
        let left = (vp_w - draw_w) * 0.5 + pan.x * excess_x;
        let top = (vp_h - draw_h) * 0.5 + pan.y * excess_y;
        div()
            .relative()
            .size_full()
            .overflow_hidden()
            .child(
                img(image)
                    .absolute()
                    .left(px(left))
                    .top(px(top))
                    .w(px(draw_w))
                    .h(px(draw_h)),
            )
            .into_any_element()
    })
    .size_full()
    .into_any_element()
}

//! A fitted image opens centred. Manual zoom keeps the image point under
//! the pointer stationary wherever the edges of the image allow it.
//!
//! Keyboard zoom (`⌘+` / `⌘-` / `⌘0`), double-click `Fit ↔ 100%` toggle,
//! and the consolidated translucent bottom HUD (gallery index, zoom controls,
//! and image metadata) live here.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use explorer::format_size;
use gpui_kit::assets::IconName as AssetIcon;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Copy, SelectAll},
    menu::{ContextMenuExt as _, PopupMenuItem},
};
use gpui_kit::{
    AnyElement, Bounds, ClipboardItem, Context, DevicePixels, Entity, IntoElement, MouseButton,
    ObjectFit, Pixels, Point, PromptLevel, Role, ScrollEvent, SharedString, Size, StyledImage as _,
    Task, TestSupportExt as _, Window, container_query, div, img, point, prelude::*, px,
};

use crate::VisionDetail;
use crate::search::{SeedTerm, backend::encode_bmp_for_budget};
use crate::theme::TABULAR_FIGURES;

use super::{
    Content, File, Stage,
    load::read_whole_picture,
    ocr::{ImageText, TextPos, TextSelection},
    picture::{Picture, STAGE_PIXEL_BYTES, decode_whole},
    render::{following_button, path_key, select_file, unsupported},
};

/// Multiplicative zoom factor for one keyboard or button step.
const ZOOM_STEP: f32 = 1.25;

const FITTED_WITHIN: f32 = 0.005;
const TEXT_HIT_PAD_PX: f32 = 4.0;

#[derive(Default)]
pub(super) struct TextOverlayState {
    pub(super) selection: Option<TextSelection>,
    pub(super) dragging: bool,
    show_boxes: bool,
}

#[derive(Default)]
pub(super) struct Zoom {
    scale: Option<f32>,
    pan: Point<f32>,
    zoomed_in: bool,
    stepped_to: Option<PathBuf>,
    drag: Option<Point<Pixels>>,
    crop_mode: bool,
    crop_drag: Option<(Point<Pixels>, Point<Pixels>)>,
    crop_task: Option<Task<()>>,
    pub(super) text: TextOverlayState,
    frame: Rc<Cell<Option<Frame>>>,
}

impl std::fmt::Debug for Zoom {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Zoom")
            .field("scale", &self.scale)
            .field("stepped_to", &self.stepped_to)
            .field("crop_mode", &self.crop_mode)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Crop {
    Unavailable,
    Offered,
    Active,
}

#[derive(Clone, Copy, Debug)]
struct Frame {
    viewport: Size<Pixels>,
    native: Size<Pixels>,
    fit: f32,
}

impl Frame {
    fn offset(self, pan: Point<f32>, scale: f32) -> Point<Pixels> {
        let drawn = self.native.map(|axis| axis * scale);
        self.constrain(point(drawn.width * pan.x, drawn.height * pan.y), scale)
    }

    fn pan(self, offset: Point<Pixels>, scale: f32) -> Point<f32> {
        let offset = self.constrain(offset, scale);
        let drawn = self.native.map(|axis| axis * scale);
        point(offset.x / drawn.width, offset.y / drawn.height)
    }

    fn constrain(self, offset: Point<Pixels>, scale: f32) -> Point<Pixels> {
        let excess = self.native.map(|axis| axis * scale).center() - self.viewport.center();
        let bound = |delta: Pixels, limit: Pixels| {
            let limit = limit.max(px(0.));
            delta.clamp(-limit, limit)
        };
        point(bound(offset.x, excess.x), bound(offset.y, excess.y))
    }
}

impl Zoom {
    fn set_scale(&mut self, frame: Frame, scale: f32, anchor: Point<Pixels>) {
        let old = self.scale.unwrap_or(frame.fit);
        let new = scale.clamp(frame.fit.min(0.01), frame.fit.max(32.));
        let offset = frame.offset(self.pan, old);
        self.pan = frame.pan(anchor - (anchor - offset) * (new / old), new);
        self.scale = Some(new);
        self.zoomed_in = new > frame.fit + FITTED_WITHIN;
    }

    pub(super) fn step(&mut self, showing: Option<&Path>, from: &Path, to: PathBuf) {
        if from != to {
            let unbroken = showing == Some(from) || self.stepped_to.as_deref() == Some(from);
            self.stepped_to = unbroken.then_some(to);
        }
    }

    pub(super) fn arriving_at(&self, path: Option<&Path>) -> Self {
        if self.zoomed_in && path.is_some() && self.stepped_to.as_deref() == path {
            Self {
                scale: self.scale,
                pan: self.pan,
                zoomed_in: true,
                ..Self::default()
            }
        } else {
            Self::default()
        }
    }

    fn reset(&mut self) {
        self.scale = None;
        self.pan = Point::default();
        self.zoomed_in = false;
        self.drag = None;
        self.crop_drag = None;
    }

    fn crop_of(&self, picture: &Picture) -> Crop {
        match (picture.vector, self.crop_mode) {
            (true, _) => Crop::Unavailable,
            (false, false) => Crop::Offered,
            (false, true) => Crop::Active,
        }
    }

    pub(super) fn clear_crop(&mut self) {
        self.crop_mode = false;
        self.crop_drag = None;
        self.crop_task = None;
    }

    pub(super) fn clear_text_selection(&mut self) -> bool {
        let had = self
            .text
            .selection
            .take()
            .is_some_and(|sel| !sel.is_empty());
        self.text.dragging = false;
        had
    }

    fn is_fitted(&self, frame: Frame) -> bool {
        self.scale
            .is_none_or(|s| (s - frame.fit).abs() < FITTED_WITHIN)
    }

    fn toggle_fit_actual(&mut self, frame: Frame, anchor: Point<Pixels>) {
        self.drag = None;
        if self.is_fitted(frame) {
            let target = if (frame.fit - 1.).abs() > 0.01 {
                1.
            } else {
                2.
            };
            self.set_scale(frame, target, anchor);
        } else {
            self.reset();
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LiveTextHud {
    Unavailable,
    Hidden,
    Highlighted,
}

#[derive(Clone)]
struct HudContext {
    path: Arc<Path>,
    quick_view: bool,
    position: Option<(usize, usize)>,
    back: Option<crate::StageView>,
    check: Option<bool>,
    following: bool,
    live_text: LiveTextHud,
    meta: SharedString,
}

impl Stage {
    fn can_zoom_image(&self) -> bool {
        matches!(self.content, Content::Image(..))
            && self.asked.mode == super::StageMode::File
            && self.asked.folder.is_none()
    }

    fn shows_pdf(&self) -> bool {
        matches!(self.content, Content::Pdf(_))
            && self.asked.mode == super::StageMode::File
            && self.asked.folder.is_none()
    }

    fn shows_mermaid_diagram(&self) -> bool {
        matches!(self.content, Content::Mermaid(_))
            && self.asked.mode == super::StageMode::File
            && self.asked.folder.is_none()
    }

    fn is_atlas_active(&self) -> bool {
        self.asked.folder.is_some()
            && self.asked.folder_layout == crate::FolderLayout::Atlas
            && !self.asked.presenting
            && self.asked.mode == super::StageMode::File
    }

    pub(crate) fn zoom_in(&mut self, cx: &mut Context<Self>) {
        if self.asked.is_compare() {
            self.compare.update(cx, super::CompareView::zoom_in);
            return;
        }
        if self.is_atlas_active() {
            self.atlas.update(cx, super::AtlasView::zoom_in);
            return;
        }
        if self.shows_pdf() {
            self.pdf.update(cx, |pdf, cx| pdf.step_scale(ZOOM_STEP, cx));
            return;
        }
        if self.shows_mermaid_diagram() {
            self.mermaid_file
                .update(cx, super::MermaidFileView::zoom_in);
            return;
        }
        if !self.can_zoom_image() {
            return;
        }
        if let Some(frame) = self.zoom.frame.get()
            && frame.fit > 0.
        {
            let target = self.zoom.scale.unwrap_or(frame.fit) * ZOOM_STEP;
            self.zoom.set_scale(frame, target, Point::default());
            cx.notify();
        }
    }

    pub(crate) fn zoom_out(&mut self, cx: &mut Context<Self>) {
        if self.asked.is_compare() {
            self.compare.update(cx, super::CompareView::zoom_out);
            return;
        }
        if self.is_atlas_active() {
            self.atlas.update(cx, super::AtlasView::zoom_out);
            return;
        }
        if self.shows_pdf() {
            self.pdf
                .update(cx, |pdf, cx| pdf.step_scale(ZOOM_STEP.recip(), cx));
            return;
        }
        if self.shows_mermaid_diagram() {
            self.mermaid_file
                .update(cx, super::MermaidFileView::zoom_out);
            return;
        }
        if !self.can_zoom_image() {
            return;
        }
        if let Some(frame) = self.zoom.frame.get()
            && frame.fit > 0.
        {
            let target = self.zoom.scale.unwrap_or(frame.fit) / ZOOM_STEP;
            self.zoom.set_scale(frame, target, Point::default());
            cx.notify();
        }
    }

    pub(crate) fn zoom_reset(&mut self, cx: &mut Context<Self>) {
        if self.asked.is_compare() {
            self.compare.update(cx, super::CompareView::zoom_reset);
            return;
        }
        if self.is_atlas_active() {
            self.atlas.update(cx, super::AtlasView::zoom_reset);
            return;
        }
        if self.shows_pdf() {
            self.pdf.update(cx, |pdf, cx| pdf.set_scale(None, cx));
            return;
        }
        if self.shows_mermaid_diagram() {
            self.mermaid_file
                .update(cx, super::MermaidFileView::zoom_reset);
            return;
        }
        if !self.can_zoom_image() {
            return;
        }
        self.zoom.reset();
        cx.notify();
    }

    fn image_hud_context(
        &self,
        file: &File,
        known_dimensions: Option<Size<DevicePixels>>,
        len: u64,
        has_text: bool,
    ) -> HudContext {
        let live_text = match (has_text, self.zoom.text.show_boxes) {
            (false, _) => LiveTextHud::Unavailable,
            (true, false) => LiveTextHud::Hidden,
            (true, true) => LiveTextHud::Highlighted,
        };
        HudContext {
            path: Arc::clone(&file.path),
            quick_view: self.quick_view,
            position: self.asked.position,
            back: self.asked.back,
            check: self.asked.check,
            following: self.asked.following && !self.asked.presenting,
            live_text,
            meta: format_image_meta(known_dimensions, &file.name, len),
        }
    }

    pub(super) fn has_image_hud(&self, cx: &Context<Self>) -> bool {
        if self.asked.presenting
            || self.asked.mode != super::StageMode::File
            || self.asked.folder.is_some()
        {
            return false;
        }
        let Content::Image(file, _) = &self.content else {
            return false;
        };
        matches!(self.images.read(cx).picture(&file.path), Some(Ok(_)))
    }

    pub(super) fn render_image(
        &self,
        file: &File,
        len: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let viewport_bounds = Rc::new(Cell::new(Bounds::default()));
        let measured = Rc::clone(&viewport_bounds);
        let viewport = div()
            .on_children_prepainted(move |bounds, _, _| {
                if let Some(child) = bounds.first() {
                    measured.set(*child);
                }
            })
            .id("stage-image")
            .test_support()
            .role(Role::Group)
            .aria_label(file.name.clone())
            .absolute()
            .inset_0()
            .flex()
            .when(!self.asked.presenting, Styled::p_6);
        let picture = match self.images.read(cx).picture(&file.path) {
            Some(Ok(picture)) => picture.clone(),
            Some(Err(_)) => {
                let muted = cx.theme().muted_foreground;
                return viewport
                    .child(unsupported(file.name.clone(), Some(len), None, muted))
                    .into_any_element();
            }
            None => return viewport.into_any_element(),
        };
        let dimensions = picture.size();
        let known_dimensions = picture.is_drawn_at_its_own_scale().then_some(dimensions);
        let crop = if self.quick_view {
            Crop::Unavailable
        } else {
            self.zoom.crop_of(&picture)
        };
        let picture = img(picture.image)
            .id(("image", path_key(&file.path)))
            .size_full()
            .object_fit(ObjectFit::Fill);
        let density = window.scale_factor();
        let native = dimensions.to_pixels(density);
        let entity = cx.entity();
        let (zoom_scale, zoom_pan, crop_drag) =
            (self.zoom.scale, self.zoom.pan, self.zoom.crop_drag);
        let text_snap = TextRenderSnapshot::of(self);
        let frame_slot = Rc::clone(&self.zoom.frame);
        let controls = !self.asked.presenting;
        let label = file.name.clone();
        let (crop_path, crop_name) = (Arc::clone(&file.path), file.name.clone());
        let hud_context =
            self.image_hud_context(file, known_dimensions, len, text_snap.text.is_some());
        viewport
            .child(container_query(move |size, window, cx| {
                let fit = (size.width / native.width)
                    .min(size.height / native.height)
                    .min(density);
                let frame = Frame {
                    viewport: size,
                    native,
                    fit,
                };
                frame_slot.set(Some(frame));
                let scale = zoom_scale.unwrap_or(fit);
                let is_fitted = zoom_scale.is_none_or(|s| (s - fit).abs() < FITTED_WITHIN);
                let drawn = native.map(|axis| axis * scale);
                let origin = size.center() - drawn.center() + frame.offset(zoom_pan, scale);
                let surface = Self::image_surface(
                    &SurfaceGeometry {
                        frame,
                        origin,
                        drawn,
                        dimensions,
                        viewport_bounds: Rc::clone(&viewport_bounds),
                        crop,
                        text_cursor: text_snap.cursor,
                        path: Arc::clone(&crop_path),
                        name: crop_name.clone(),
                    },
                    window,
                    &entity,
                );
                let marquee = crop_drag
                    .and_then(|(a, b)| render_crop_marquee(a, b, viewport_bounds.get(), cx));
                let text_overlays = text_snap.overlays(drawn, crop != Crop::Active, cx);
                surface
                    .child(picture_at(origin, drawn, label, picture, text_overlays))
                    .children(marquee)
                    .when(controls && fit > 0., |el| {
                        el.child(image_hud(
                            &entity,
                            frame,
                            scale,
                            is_fitted,
                            crop,
                            &hud_context,
                            window,
                            cx,
                        ))
                    })
            }))
            .into_any_element()
    }

    fn image_surface(
        geom: &SurfaceGeometry,
        window: &Window,
        entity: &Entity<Self>,
    ) -> impl ParentElement + Styled + IntoElement + use<> {
        let (frame, crop) = (geom.frame, geom.crop);
        let fit = frame.fit;
        let can_pan =
            geom.drawn.width > frame.viewport.width || geom.drawn.height > frame.viewport.height;
        let (down_bounds, down_origin, down_drawn) =
            (Rc::clone(&geom.viewport_bounds), geom.origin, geom.drawn);
        let (move_bounds, move_origin, move_drawn) =
            (Rc::clone(&geom.viewport_bounds), geom.origin, geom.drawn);
        let scroll_bounds = Rc::clone(&geom.viewport_bounds);
        let up_geom = CropCommitContext {
            bounds: Rc::clone(&geom.viewport_bounds),
            path: Arc::clone(&geom.path),
            name: geom.name.clone(),
            origin: geom.origin,
            drawn: geom.drawn,
            dimensions: geom.dimensions,
        };
        let up_out_geom = up_geom.clone();
        let menu_stage = entity.clone();
        div()
            .id("stage-image-surface")
            .relative()
            .size_full()
            .overflow_hidden()
            .when(crop == Crop::Active, |el| {
                el.cursor(gpui_kit::CursorStyle::Crosshair)
            })
            .when(crop != Crop::Active && geom.text_cursor, |el| {
                el.cursor(gpui_kit::CursorStyle::IBeam)
            })
            .when(crop != Crop::Active && !geom.text_cursor && can_pan, |el| {
                el.cursor(gpui_kit::CursorStyle::OpenHand)
            })
            .on_mouse_down(
                MouseButton::Left,
                window.listener_for(
                    entity,
                    move |stage, event: &gpui_kit::MouseDownEvent, window, cx| {
                        let vp = down_bounds.get();
                        let img_bounds = Bounds::new(vp.origin + down_origin, down_drawn);
                        stage.handle_image_mouse_down(
                            event,
                            frame,
                            crop,
                            can_pan,
                            vp.center(),
                            img_bounds,
                            window,
                            cx,
                        );
                    },
                ),
            )
            .on_scroll(
                window.listener_for(entity, move |stage, event: &ScrollEvent, _, cx| {
                    let delta = event.delta.pixel_delta(px(32.)).y;
                    if delta == px(0.) || fit <= 0. {
                        return;
                    }
                    let factor = 2_f32.powf(delta / px(128.));
                    stage.zoom.set_scale(
                        frame,
                        stage.zoom.scale.unwrap_or(fit) * factor,
                        event.position - scroll_bounds.get().center(),
                    );
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .on_mouse_move(window.listener_for(
                entity,
                move |stage, event: &gpui_kit::MouseMoveEvent, _, cx| {
                    let img_bounds =
                        Bounds::new(move_bounds.get().origin + move_origin, move_drawn);
                    stage.handle_image_mouse_move(event, frame, fit, img_bounds, cx);
                },
            ))
            .on_mouse_up(
                MouseButton::Left,
                window.listener_for(entity, move |stage, _, window, cx| {
                    stage.zoom.drag = None;
                    stage.finish_text_drag(cx);
                    stage.finish_image_crop(&up_geom, window, cx);
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                window.listener_for(entity, move |stage, _, window, cx| {
                    stage.zoom.drag = None;
                    stage.finish_text_drag(cx);
                    stage.finish_image_crop(&up_out_geom, window, cx);
                }),
            )
            .context_menu(move |menu, _, cx| build_image_context_menu(menu, &menu_stage, cx))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "pointer dispatch combines zoom frame, crop state, viewport center, and image bounds"
    )]
    fn handle_image_mouse_down(
        &mut self,
        event: &gpui_kit::MouseDownEvent,
        frame: Frame,
        crop: Crop,
        can_pan: bool,
        viewport_center: Point<Pixels>,
        img_bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let crops = self.zoom.crop_mode || event.modifiers.shift;
        if crops && crop != Crop::Unavailable {
            self.zoom.drag = None;
            self.zoom.text.dragging = false;
            self.zoom.crop_drag = Some((event.position, event.position));
            cx.notify();
            return;
        }
        if let Some(text) = self.current_image_text()
            && let Some(pos) = hit_test_screen(&text, event.position, img_bounds)
        {
            window.focus(&self.focus_handle, cx);
            self.zoom.drag = None;
            match event.click_count {
                1 => {
                    self.zoom.text.selection = Some(TextSelection {
                        anchor: pos,
                        focus: pos,
                    });
                    self.zoom.text.dragging = true;
                }
                2 => {
                    self.zoom.text.selection = screen_to_norm(event.position, img_bounds)
                        .and_then(|(x, _)| text.word_selection(pos.line, x));
                    self.zoom.text.dragging = false;
                }
                _ => {
                    self.zoom.text.selection = text.line_selection(pos.line);
                    self.zoom.text.dragging = false;
                }
            }
            cx.notify();
            return;
        }
        let cleared = self.zoom.clear_text_selection();
        if event.click_count == 2 && frame.fit > 0. {
            self.zoom
                .toggle_fit_actual(frame, event.position - viewport_center);
            cx.notify();
            return;
        }
        self.zoom.drag = can_pan.then_some(event.position);
        if cleared {
            cx.notify();
        }
    }

    fn finish_text_drag(&mut self, cx: &mut Context<Self>) {
        if !self.zoom.text.dragging {
            return;
        }
        self.zoom.text.dragging = false;
        if self
            .zoom
            .text
            .selection
            .is_some_and(TextSelection::is_empty)
        {
            self.zoom.text.selection = None;
        }
        cx.notify();
    }

    fn handle_image_mouse_move(
        &mut self,
        event: &gpui_kit::MouseMoveEvent,
        frame: Frame,
        fit: f32,
        img_bounds: Bounds<Pixels>,
        cx: &mut Context<Self>,
    ) {
        if event.pressed_button != Some(MouseButton::Left) {
            self.zoom.drag = None;
            self.zoom.text.dragging = false;
            if self.zoom.crop_drag.take().is_some() {
                cx.notify();
            }
            return;
        }
        if self.zoom.text.dragging {
            if let Some(text) = self.current_image_text()
                && let Some((nx, ny)) = screen_to_norm(event.position, img_bounds)
                && let Some(pos) = text.nearest_pos(nx.clamp(0.0, 1.0), ny.clamp(0.0, 1.0))
                && let Some(sel) = &mut self.zoom.text.selection
                && sel.focus != pos
            {
                sel.focus = pos;
                cx.notify();
            }
            return;
        }
        if let Some((start, _)) = self.zoom.crop_drag {
            self.zoom.crop_drag = Some((start, event.position));
            cx.notify();
            return;
        }
        if let Some(last) = self.zoom.drag {
            let scale = self.zoom.scale.unwrap_or(fit);
            let offset = frame.offset(self.zoom.pan, scale);
            self.zoom.pan = frame.pan(offset + (event.position - last), scale);
            self.zoom.drag = Some(event.position);
            cx.notify();
        }
    }

    fn finish_image_crop(
        &mut self,
        ctx: &CropCommitContext,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some((start, end)) = self.zoom.crop_drag.take() else {
            return;
        };
        self.zoom.crop_mode = false;
        let img_bounds = Bounds::new(ctx.bounds.get().origin + ctx.origin, ctx.drawn);
        let native_px = (
            u32::try_from(ctx.dimensions.width.0).unwrap_or(0),
            u32::try_from(ctx.dimensions.height.0).unwrap_or(0),
        );
        let Some(rect) = map_crop_rect_to_image_pixels(start, end, img_bounds, native_px) else {
            cx.notify();
            return;
        };
        let path = Arc::clone(&ctx.path);
        let label = format!("Crop: {}", ctx.name);
        self.zoom.crop_task = Some(cx.spawn_in(window, async move |this, cx| {
            let seed = cx
                .background_spawn(async move {
                    crop_image_file_to_bmp(&path, rect).map(|bmp| SeedTerm::image_crop(label, bmp))
                })
                .await;
            let _alive = this.update_in(cx, |stage, window, cx| {
                stage.zoom.crop_task = None;
                match seed {
                    Ok(seed) => stage
                        .state
                        .update(cx, |s, cx| s.find_similar_with_seeds(vec![seed], cx)),
                    Err(err) => drop(window.prompt(
                        PromptLevel::Warning,
                        "Couldn't crop picture",
                        Some(&err.to_string()),
                        &["OK"],
                        cx,
                    )),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }
}

#[derive(Clone)]
struct CropCommitContext {
    bounds: Rc<Cell<Bounds<Pixels>>>,
    path: Arc<Path>,
    name: SharedString,
    origin: Point<Pixels>,
    drawn: Size<Pixels>,
    dimensions: Size<DevicePixels>,
}

struct TextRenderSnapshot {
    text: Option<Arc<ImageText>>,
    selection: Option<TextSelection>,
    show_boxes: bool,
    cursor: bool,
}

impl TextRenderSnapshot {
    fn of(stage: &Stage) -> Self {
        let text = stage.current_image_text();
        let cursor = text.is_some() && stage.zoom.text.dragging;
        Self {
            text,
            selection: stage.zoom.text.selection,
            show_boxes: stage.zoom.text.show_boxes,
            cursor,
        }
    }

    fn overlays(
        &self,
        drawn: Size<Pixels>,
        interactive_cursor: bool,
        cx: &gpui_kit::App,
    ) -> Vec<AnyElement> {
        self.text.as_deref().map_or_else(Vec::new, |text| {
            render_text_overlays(
                text,
                drawn,
                self.show_boxes,
                interactive_cursor,
                self.selection,
                cx,
            )
        })
    }
}

struct SurfaceGeometry {
    frame: Frame,
    origin: Point<Pixels>,
    drawn: Size<Pixels>,
    dimensions: Size<DevicePixels>,
    viewport_bounds: Rc<Cell<Bounds<Pixels>>>,
    crop: Crop,
    text_cursor: bool,
    path: Arc<Path>,
    name: SharedString,
}

fn build_image_context_menu(
    menu: gpui_kit::component::menu::PopupMenu,
    stage: &Entity<Stage>,
    cx: &gpui_kit::App,
) -> gpui_kit::component::menu::PopupMenu {
    let stage = stage.read(cx);
    let Some(text) = stage.current_image_text() else {
        return menu;
    };
    let has_selection = stage.selected_image_text().is_some();
    let all_text = text.full_text();
    menu.when(has_selection, |menu| menu.menu("Copy Text", Box::new(Copy)))
        .menu("Select All Text", Box::new(SelectAll))
        .item(
            PopupMenuItem::new("Copy All Text").on_click(move |_, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(all_text.clone()));
            }),
        )
}

fn screen_to_norm(pos: Point<Pixels>, img_bounds: Bounds<Pixels>) -> Option<(f32, f32)> {
    let w = img_bounds.size.width.as_f32();
    let h = img_bounds.size.height.as_f32();
    if w <= 1.0 || h <= 1.0 {
        return None;
    }
    Some((
        (pos.x - img_bounds.origin.x).as_f32() / w,
        (pos.y - img_bounds.origin.y).as_f32() / h,
    ))
}

fn hit_test_screen(
    text: &ImageText,
    pos: Point<Pixels>,
    img_bounds: Bounds<Pixels>,
) -> Option<TextPos> {
    let (nx, ny) = screen_to_norm(pos, img_bounds)?;
    let pad_x = (TEXT_HIT_PAD_PX / img_bounds.size.width.as_f32()).min(0.05);
    let pad_y = (TEXT_HIT_PAD_PX / img_bounds.size.height.as_f32()).min(0.05);
    text.hit_test(nx, ny, pad_x, pad_y)
}

fn render_text_overlays(
    text: &ImageText,
    drawn: Size<Pixels>,
    show_boxes: bool,
    interactive_cursor: bool,
    selection: Option<TextSelection>,
    cx: &gpui_kit::App,
) -> Vec<AnyElement> {
    let theme = cx.theme();
    let primary = theme.primary;
    let dark = theme.is_dark();
    let mut overlays = Vec::new();
    for (ix, line) in text.lines.iter().enumerate() {
        if interactive_cursor {
            let pad = px(TEXT_HIT_PAD_PX);
            overlays.push(
                div()
                    .absolute()
                    .left(drawn.width * line.rect.left - pad)
                    .top(drawn.height * line.rect.top - pad)
                    .w((drawn.width * line.rect.width).max(px(2.)) + pad * 2.)
                    .h((drawn.height * line.rect.height).max(px(2.)) + pad * 2.)
                    .cursor(gpui_kit::CursorStyle::IBeam)
                    .into_any_element(),
            );
        }
        if show_boxes {
            overlays.push(
                div()
                    .id(("ocr-line", ix))
                    .test_support()
                    .absolute()
                    .left(drawn.width * line.rect.left)
                    .top(drawn.height * line.rect.top)
                    .w((drawn.width * line.rect.width).max(px(2.)))
                    .h((drawn.height * line.rect.height).max(px(2.)))
                    .rounded(px(2.))
                    .bg(primary.opacity(if dark { 0.14 } else { 0.10 }))
                    .border_1()
                    .border_color(primary.opacity(if dark { 0.55 } else { 0.45 }))
                    .into_any_element(),
            );
        }
    }
    if let Some(sel) = selection.filter(|sel| !sel.is_empty()) {
        for (ix, rect) in text.selection_rects(sel).into_iter().enumerate() {
            overlays.push(
                div()
                    .id(("ocr-selection", ix))
                    .test_support()
                    .absolute()
                    .left(drawn.width * rect.left)
                    .top(drawn.height * rect.top)
                    .w((drawn.width * rect.width).max(px(2.)))
                    .h((drawn.height * rect.height).max(px(2.)))
                    .rounded(px(2.))
                    .bg(primary.opacity(if dark { 0.38 } else { 0.30 }))
                    .into_any_element(),
            );
        }
    }
    overlays
}

fn render_crop_marquee(
    a: Point<Pixels>,
    b: Point<Pixels>,
    viewport_bounds: Bounds<Pixels>,
    cx: &gpui_kit::App,
) -> Option<AnyElement> {
    let left = a.x.min(b.x) - viewport_bounds.origin.x;
    let top = a.y.min(b.y) - viewport_bounds.origin.y;
    let w = (a.x - b.x).abs();
    let h = (a.y - b.y).abs();
    if w < px(4.) || h < px(4.) {
        return None;
    }
    let primary = cx.theme().primary;
    Some(
        div()
            .id("stage-crop-marquee")
            .test_support()
            .absolute()
            .left(left)
            .top(top)
            .w(w)
            .h(h)
            .rounded_sm()
            .bg(primary.opacity(0.16))
            .border_2()
            .border_color(primary)
            .into_any_element(),
    )
}

/// Maps a viewport drag marquee onto native `(x, y, width, height)` image pixels.
#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "screen marquee coordinates scale cleanly into bounded image pixels"
)]
fn map_crop_rect_to_image_pixels(
    start: Point<Pixels>,
    end: Point<Pixels>,
    img_bounds: Bounds<Pixels>,
    (native_w, native_h): (u32, u32),
) -> Option<(u32, u32, u32, u32)> {
    let img_w = img_bounds.size.width.as_f32();
    let img_h = img_bounds.size.height.as_f32();
    if img_w <= 1.0 || img_h <= 1.0 || native_w == 0 || native_h == 0 {
        return None;
    }
    let ox = img_bounds.origin.x.as_f32();
    let oy = img_bounds.origin.y.as_f32();
    let left_screen = start.x.as_f32().min(end.x.as_f32()).clamp(ox, ox + img_w);
    let top_screen = start.y.as_f32().min(end.y.as_f32()).clamp(oy, oy + img_h);
    let right_screen = start.x.as_f32().max(end.x.as_f32()).clamp(ox, ox + img_w);
    let bottom_screen = start.y.as_f32().max(end.y.as_f32()).clamp(oy, oy + img_h);
    if (right_screen - left_screen) < 8.0 || (bottom_screen - top_screen) < 8.0 {
        return None;
    }
    let left_px = (((left_screen - ox) / img_w) * native_w as f32).floor() as u32;
    let top_px = (((top_screen - oy) / img_h) * native_h as f32).floor() as u32;
    let right_px = (((right_screen - ox) / img_w) * native_w as f32).ceil() as u32;
    let bottom_px = (((bottom_screen - oy) / img_h) * native_h as f32).ceil() as u32;
    let crop_x = left_px.min(native_w.saturating_sub(1));
    let crop_y = top_px.min(native_h.saturating_sub(1));
    let crop_w = right_px
        .saturating_sub(crop_x)
        .max(1)
        .min(native_w - crop_x);
    let crop_h = bottom_px
        .saturating_sub(crop_y)
        .max(1)
        .min(native_h - crop_y);
    Some((crop_x, crop_y, crop_w, crop_h))
}

/// Crops the picture at `path`, turned as it is drawn, to `(x, y, width,
/// height)` and encodes that as BMP, no larger than the encoder looks at.
fn crop_image_file_to_bmp(
    path: &Path,
    (x, y, w, h): (u32, u32, u32, u32),
) -> anyhow::Result<Vec<u8>> {
    let (_, bytes) = read_whole_picture(path)?;
    let img = decode_whole(&bytes, STAGE_PIXEL_BYTES)?;
    let cx = x.min(img.width().saturating_sub(1));
    let cy = y.min(img.height().saturating_sub(1));
    let cw = w.max(1).min(img.width().saturating_sub(cx));
    let ch = h.max(1).min(img.height().saturating_sub(cy));
    let cropped = img.crop_imm(cx, cy, cw, ch).to_rgb8();
    encode_bmp_for_budget(&cropped, VisionDetail::Detailed.max_tokens())
}

fn picture_at(
    origin: Point<Pixels>,
    drawn: Size<Pixels>,
    label: SharedString,
    picture: impl IntoElement,
    text_overlays: Vec<AnyElement>,
) -> impl IntoElement {
    div()
        .id("zoom-picture")
        .test_support()
        .role(Role::Image)
        .aria_label(label)
        .absolute()
        .flex()
        .left(origin.x)
        .top(origin.y)
        .w(drawn.width)
        .h(drawn.height)
        .child(picture)
        .children(text_overlays)
}

fn hud_zoom_buttons(
    stage: &Entity<Stage>,
    frame: Frame,
    scale: f32,
    is_fitted: bool,
    window: &Window,
) -> impl Iterator<Item = Button> {
    zoom_buttons(
        stage,
        (scale, is_fitted),
        "Fit image to window",
        window,
        move |stage, target, cx| {
            if let Some(scale) = target {
                stage.zoom.set_scale(frame, scale, Point::default());
            } else {
                stage.zoom.reset();
            }
            cx.notify();
        },
    )
}

pub(super) fn zoom_buttons(
    stage: &Entity<Stage>,
    (scale, is_fitted): (f32, bool),
    fit: &'static str,
    window: &Window,
    set: impl Fn(&mut Stage, Option<f32>, &mut Context<Stage>) + Clone + 'static,
) -> impl Iterator<Item = Button> {
    let is_actual = !is_fitted && (scale - 1.).abs() < 0.005;
    [
        (
            "zoom-out",
            "−".to_owned(),
            "Zoom out",
            false,
            Some(scale / ZOOM_STEP),
        ),
        (
            "zoom-actual",
            format!("{:.0}%", scale * 100.),
            "Actual size (100%)",
            is_actual,
            Some(1.),
        ),
        (
            "zoom-in",
            "+".to_owned(),
            "Zoom in",
            false,
            Some(scale * ZOOM_STEP),
        ),
        ("zoom-fit", "Fit".to_owned(), fit, is_fitted, None),
    ]
    .into_iter()
    .map(move |(id, label, tip, selected, target)| {
        let set = set.clone();
        Button::new(id)
            .label(label)
            .font_features(TABULAR_FIGURES.clone())
            .small()
            .compact()
            .ghost()
            .selected(selected)
            .tooltip(tip)
            .accessibility_label(tip)
            .on_click(window.listener_for(stage, move |stage, _, _, cx| {
                set(stage, target, cx);
            }))
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "HUD renders image zoom controls, crop toggle, similarity action, and metadata"
)]
fn image_hud(
    stage: &Entity<Stage>,
    frame: Frame,
    scale: f32,
    is_fitted: bool,
    crop: Crop,
    info: &HudContext,
    window: &Window,
    cx: &gpui_kit::App,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let has_nav =
        info.back.is_some() || info.position.is_some() || info.check.is_some() || info.following;
    let show_meta = frame.viewport.width >= px(480.);
    let divider = || div().w(px(1.)).h_3p5().mx_1().bg(theme.border);

    let back = info.back.map(|destination| {
        let (label, icon) = if destination == crate::StageView::Folder {
            ("Back to Folder", AssetIcon::Folder)
        } else {
            ("Gallery", AssetIcon::LayoutGrid)
        };
        Button::new("gallery-button")
            .icon(Icon::new(icon).text_color(theme.muted_foreground))
            .ghost()
            .compact()
            .small()
            .tooltip(label)
            .accessibility_label(label)
            .on_click(window.listener_for(stage, |this, _, window, cx| {
                this.show_gallery(false, window, cx);
            }))
    });

    let position = info.position.map(|(at, of)| {
        let text: SharedString = format!("{at} / {of}").into();
        div()
            .id("stage-position")
            .test_support()
            .role(Role::Label)
            .aria_label(text.clone())
            .px_1()
            .font_family(theme.mono_font_family.clone())
            .font_features(TABULAR_FIGURES.clone())
            .text_xs()
            .whitespace_nowrap()
            .text_color(theme.muted_foreground)
            .child(text)
    });

    let mut tool_btns = if info.quick_view {
        Vec::new()
    } else {
        hud_search_buttons(stage, &info.path, crop, window, cx)
    };
    if let Some(btn) = hud_live_text_button(stage, info.live_text, window, cx) {
        tool_btns.push(btn);
    }

    let pill = h_flex()
        .id("image-hud")
        .test_support()
        .cursor_default()
        .items_center()
        .gap_0p5()
        .px_2()
        .py_1()
        .rounded_full()
        .bg(theme
            .popover
            .opacity(if theme.is_dark() { 0.86 } else { 0.90 }))
        .border_1()
        .border_color(theme.border)
        .shadow_md()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .children(back)
        .children(position)
        .children(
            info.check
                .map(|selected| div().px_1().child(select_file(stage, selected, window))),
        )
        .when(info.following, |row| row.child(following_button(cx)))
        .when(has_nav, |row| row.child(divider()))
        .children(hud_zoom_buttons(stage, frame, scale, is_fitted, window))
        .when(!tool_btns.is_empty(), |row| {
            row.child(divider()).children(tool_btns)
        })
        .when(show_meta, |row| {
            row.child(divider()).child(
                div()
                    .id("image-meta")
                    .test_support()
                    .role(Role::Label)
                    .aria_label(info.meta.clone())
                    .px_1p5()
                    .font_family(theme.mono_font_family.clone())
                    .font_features(TABULAR_FIGURES.clone())
                    .text_xs()
                    .whitespace_nowrap()
                    .text_color(theme.muted_foreground)
                    .child(info.meta.clone()),
            )
        });

    div()
        .absolute()
        .bottom_2()
        .left_0()
        .right_0()
        .flex()
        .justify_center()
        .child(pill)
}

fn hud_search_buttons(
    stage: &Entity<Stage>,
    path: &Arc<Path>,
    crop: Crop,
    window: &Window,
    cx: &gpui_kit::App,
) -> Vec<Button> {
    if !path.is_absolute() {
        return Vec::new();
    }
    let theme = cx.theme();
    let similar_path = Arc::clone(path);
    let find_similar = Button::new("stage-find-similar")
        .icon(Icon::new(AssetIcon::Sparkles).text_color(theme.muted_foreground))
        .ghost()
        .compact()
        .small()
        .tooltip("Find Similar")
        .accessibility_label("Find Similar")
        .on_click(window.listener_for(stage, move |this, _, _, cx| {
            this.state
                .update(cx, |s, cx| s.find_similar(similar_path.to_path_buf(), cx));
        }));
    let crop_region = (crop != Crop::Unavailable).then(|| {
        Button::new("stage-crop-search")
            .icon(
                Icon::new(AssetIcon::Crop).text_color(if crop == Crop::Active {
                    theme.primary
                } else {
                    theme.muted_foreground
                }),
            )
            .ghost()
            .compact()
            .small()
            .selected(crop == Crop::Active)
            .tooltip("Crop Region to Search")
            .accessibility_label("Crop Region to Search")
            .on_click(window.listener_for(stage, move |this, _, _, cx| {
                this.zoom.crop_mode = !this.zoom.crop_mode;
                this.zoom.crop_drag = None;
                this.zoom.text.dragging = false;
                cx.notify();
            }))
    });
    std::iter::once(find_similar).chain(crop_region).collect()
}

fn hud_live_text_button(
    stage: &Entity<Stage>,
    mode: LiveTextHud,
    window: &Window,
    cx: &gpui_kit::App,
) -> Option<Button> {
    if mode == LiveTextHud::Unavailable {
        return None;
    }
    let active = mode == LiveTextHud::Highlighted;
    let theme = cx.theme();
    let tip = if active {
        "Hide Text Highlights"
    } else {
        "Highlight Text"
    };
    Some(
        Button::new("stage-live-text")
            .icon(Icon::new(AssetIcon::ScanText).text_color(if active {
                theme.primary
            } else {
                theme.muted_foreground
            }))
            .ghost()
            .compact()
            .small()
            .selected(active)
            .tooltip(tip)
            .accessibility_label("Highlight Text")
            .on_click(window.listener_for(stage, |this, _, window, cx| {
                this.zoom.text.show_boxes = !this.zoom.text.show_boxes;
                window.focus(&this.focus_handle, cx);
                cx.notify();
            })),
    )
}

/// Formats crisp image metadata (`3840 × 2160 · PNG · 4.2 MB`).
fn format_image_meta(dimensions: Option<Size<DevicePixels>>, name: &str, len: u64) -> SharedString {
    let dimensions = dimensions.map(|size| format!("{} × {}", size.width.0, size.height.0));
    [dimensions, image_format_label(name), Some(format_size(len))]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ")
        .into()
}

fn image_format_label(name: &str) -> Option<String> {
    let ext = Path::new(name).extension()?.to_str()?;
    if ext.is_empty() {
        return None;
    }
    if explorer::is_camera_raw_extension(ext) {
        return Some(format!("{} preview", ext.to_ascii_uppercase()));
    }
    let normalized = match ext.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => "JPEG".to_owned(),
        "tif" | "tiff" => "TIFF".to_owned(),
        "hif" => "HEIF".to_owned(),
        other => other.to_ascii_uppercase(),
    };
    Some(normalized)
}

#[cfg(test)]
mod tests {
    use gpui_kit::{DevicePixels, Size};

    use super::{Frame, Zoom, format_image_meta};
    use crate::stage::picture::fixtures;
    use gpui_kit::{Point, point, px, size};
    use std::path::Path;

    #[test]
    fn image_metadata_formats_dimensions_format_and_size() {
        let dims = Some(Size {
            width: DevicePixels(3840),
            height: DevicePixels(2160),
        });
        assert_eq!(
            format_image_meta(dims, "hero.png", 4 * 1024 * 1024).as_ref(),
            "3840 × 2160 · PNG · 4.0 MB"
        );
        assert_eq!(
            format_image_meta(dims, "photo.jpg", 85 * 1024).as_ref(),
            "3840 × 2160 · JPEG · 85.0 KB"
        );
        assert_eq!(
            format_image_meta(dims, "shot.nef", 24 * 1024 * 1024).as_ref(),
            "3840 × 2160 · NEF preview · 24.0 MB"
        );
        assert_eq!(
            format_image_meta(dims, "untitled", 512).as_ref(),
            "3840 × 2160 · 512 B"
        );
        assert_eq!(
            format_image_meta(None, "map.svg", 512).as_ref(),
            "SVG · 512 B"
        );
    }

    #[test]
    fn double_click_toggles_between_fit_and_actual_size() {
        let frame = Frame {
            viewport: size(px(800.), px(600.)),
            native: size(px(1600.), px(1200.)),
            fit: 0.5,
        };
        let mut zoom = Zoom::default();
        assert!(zoom.is_fitted(frame));
        zoom.toggle_fit_actual(frame, Point::default());
        assert_eq!(zoom.scale, Some(1.0));
        assert!(!zoom.is_fitted(frame));
        zoom.toggle_fit_actual(frame, Point::default());
        assert!(zoom.is_fitted(frame));
        assert_eq!(zoom.scale, None);
    }

    #[test]
    fn a_step_keeps_the_place_in_pictures_of_any_size_inside_their_edges() {
        let frame = |width: f32, height: f32| Frame {
            viewport: size(px(800.), px(600.)),
            native: size(px(width), px(height)),
            fit: (800. / width).min(600. / height),
        };
        let (large, tall) = (frame(4000., 3000.), frame(1000., 3000.));
        let (from, to) = (Path::new("a"), Path::new("b"));
        let mut zoom = Zoom::default();
        zoom.set_scale(large, 1., Point::default());
        zoom.pan = large.pan(point(px(1600.), px(-300.)), 1.);
        zoom.step(Some(from), from, to.to_owned());
        let zoom = zoom.arriving_at(Some(to));
        assert_eq!(zoom.scale, Some(1.));
        assert_eq!(large.offset(zoom.pan, 1.), point(px(1600.), px(-300.)));
        assert_eq!(tall.offset(zoom.pan, 1.), point(px(100.), px(-300.)));
    }

    #[test]
    fn only_an_unbroken_run_of_steps_keeps_the_zoom() {
        let frame = Frame {
            viewport: size(px(800.), px(600.)),
            native: size(px(1600.), px(1200.)),
            fit: 0.5,
        };
        let [a, b, c] = ["a", "b", "c"].map(Path::new);
        let zoomed = |scale: f32| {
            let mut zoom = Zoom::default();
            zoom.set_scale(frame, scale, Point::default());
            zoom
        };
        let mut quick = zoomed(2.);
        quick.step(Some(a), a, b.to_owned());
        quick.step(Some(a), b, c.to_owned());
        assert_eq!(quick.arriving_at(Some(c)).scale, Some(2.));

        let mut opened_between = zoomed(2.);
        opened_between.step(Some(a), b, c.to_owned());
        assert_eq!(opened_between.arriving_at(Some(c)).scale, None);

        let mut opened_after = zoomed(2.);
        opened_after.step(Some(a), a, b.to_owned());
        assert_eq!(opened_after.arriving_at(Some(c)).scale, None);
        assert_eq!(opened_after.arriving_at(None).scale, None);

        for out in [0.5, 0.25] {
            let mut zoom = zoomed(out);
            zoom.step(Some(a), a, b.to_owned());
            assert_eq!(zoom.arriving_at(Some(b)).scale, None);
        }
    }

    #[test]
    fn crop_marquee_maps_and_crops_source_image_to_bmp() {
        let img_bounds = gpui_kit::Bounds::new(point(px(100.), px(50.)), size(px(400.), px(200.)));
        let rect = super::map_crop_rect_to_image_pixels(
            point(px(200.), px(100.)),
            point(px(300.), px(150.)),
            img_bounds,
            (800, 400),
        )
        .unwrap();
        assert_eq!(rect, (200, 100, 200, 100));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.png");
        let img = image::RgbImage::from_pixel(64, 32, image::Rgb([12, 34, 56]));
        img.save(&path).unwrap();
        let bytes = super::crop_image_file_to_bmp(&path, (8, 4, 20, 12)).unwrap();
        let decoded = image::load_from_memory(&bytes).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (20, 12));
    }

    #[test]
    fn a_crop_is_of_the_picture_as_it_is_drawn() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("turned.jpg");
        std::fs::write(&path, fixtures::turned_jpeg(80, 40)).unwrap();
        let half = |top| {
            let bmp = super::crop_image_file_to_bmp(&path, (0, top, 40, 40)).unwrap();
            image::load_from_memory(&bmp).unwrap().to_rgb8()
        };
        for (top, strong, weak) in [(0, 0, 2), (40, 2, 0)] {
            let half = half(top);
            assert_eq!(half.dimensions(), (40, 40));
            for (x, y) in [(4, 4), (35, 4), (4, 35), (35, 35)] {
                let pixel = half.get_pixel(x, y);
                assert!(pixel[strong] > 150 && pixel[weak] < 100, "{top}: {pixel:?}");
            }
        }
    }

    #[test]
    fn a_crop_is_no_larger_than_the_encoder_looks_at() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.bmp");
        fixtures::sparse_bitmap(&path, 4_000);
        let crop = super::crop_image_file_to_bmp(&path, (0, 0, 4_000, 4_000)).unwrap();
        assert!(crop.len() < 2 * 1024 * 1024, "{} bytes", crop.len());
    }
}

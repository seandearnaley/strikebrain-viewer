use std::cell::Cell;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::assets::IconName as Icons;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, AppContext as _, Bounds, Context, CursorStyle, Entity, IntoElement,
    MouseButton, MouseDownEvent, MouseMoveEvent, ObjectFit, ParentElement as _, Pixels, Point,
    Render, RenderImage, Role, ScrollEvent, SharedString, Size, StatefulInteractiveElement as _,
    Styled as _, StyledImage as _, SvgRenderer, SvgSize, Task, TestSupportExt as _, Window,
    container_query, div, img, prelude::*, px,
};
use strikebrain_mermaid::{CancelToken, MermaidRenderer};

use super::{
    FITTED_EPSILON, GpuiTextMetrics, INSPECTOR_MAX_SCALE, INSPECTOR_MIN_SCALE, INSPECTOR_ZOOM_STEP,
    InspectorFrame, RenderedCard, build_renderer, raster_bucket, render_card_blocking,
    render_source_block,
};
use crate::stage::load::Stamp;

const STANDALONE_CONTAINER_WIDTH: f32 = 960.0;

enum FileRenderState {
    Pending,
    Ready(RenderedCard),
    Failed(SharedString),
}

pub(crate) struct MermaidFileView {
    path: Option<Arc<Path>>,
    stamp: Option<Stamp>,
    name: SharedString,
    source: SharedString,
    presenting: bool,
    rendered_dark: Option<bool>,
    state: FileRenderState,
    display_image: Option<Arc<RenderImage>>,
    extra_image: Option<Arc<RenderImage>>,
    raster_scale: f32,
    pending_scale: Option<f32>,
    raster_task: Option<Task<()>>,
    scale: Option<f32>,
    pan: Point<f32>,
    drag: Option<Point<Pixels>>,
    frame: Rc<Cell<Option<InspectorFrame>>>,
    svg: SvgRenderer,
    metrics: Arc<GpuiTextMetrics>,
    light_renderer: Option<Arc<MermaidRenderer>>,
    dark_renderer: Option<Arc<MermaidRenderer>>,
    render_generation: u64,
    in_flight: Option<(bool, CancelToken, Task<()>)>,
}

impl std::fmt::Debug for MermaidFileView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MermaidFileView")
            .field("path", &self.path)
            .field("presenting", &self.presenting)
            .field("scale", &self.scale)
            .finish_non_exhaustive()
    }
}

impl MermaidFileView {
    pub(crate) fn new(cx: &mut Context<Self>) -> Self {
        let svg = cx.svg_renderer();
        let metrics = Arc::new(GpuiTextMetrics::new(svg.clone()));
        cx.on_release(|this, cx| {
            this.cancel_in_flight();
            this.raster_task = None;
            this.release_images(cx);
        })
        .detach();
        Self {
            path: None,
            stamp: None,
            name: SharedString::default(),
            source: SharedString::default(),
            presenting: false,
            rendered_dark: None,
            state: FileRenderState::Pending,
            display_image: None,
            extra_image: None,
            raster_scale: 1.0,
            pending_scale: None,
            raster_task: None,
            scale: None,
            pan: Point::default(),
            drag: None,
            frame: Rc::new(Cell::new(None)),
            svg,
            metrics,
            light_renderer: None,
            dark_renderer: None,
            render_generation: 0,
            in_flight: None,
        }
    }

    pub(crate) fn show(
        &mut self,
        path: &Arc<Path>,
        stamp: Stamp,
        name: SharedString,
        source: &SharedString,
        cx: &mut Context<Self>,
    ) {
        if self.path.as_ref() == Some(path) && self.stamp == Some(stamp) && self.source == *source {
            if let Some(scale) = self.scale {
                self.ensure_sharp_raster(scale, cx);
            }
            return;
        }
        self.cancel_in_flight();
        self.raster_task = None;
        self.pending_scale = None;
        self.release_images(cx);
        self.path = Some(Arc::clone(path));
        self.stamp = Some(stamp);
        self.name = name;
        self.source = source.clone();
        self.rendered_dark = None;
        self.state = FileRenderState::Pending;
        self.raster_scale = 1.0;
        self.scale = None;
        self.pan = Point::default();
        self.drag = None;
        self.frame.set(None);
        cx.notify();
    }

    pub(crate) fn rest(&mut self, cx: &mut Context<Self>) {
        self.cancel_in_flight();
        self.raster_task = None;
        self.pending_scale = None;
        self.drag = None;
        cx.notify();
    }

    pub(crate) fn clear(&mut self, cx: &mut Context<Self>) {
        if self.path.take().is_some() {
            self.rendered_dark = None;
            self.release_images(cx);
            self.rest(cx);
        }
    }

    pub(crate) fn present(&mut self, presenting: bool, cx: &mut Context<Self>) {
        if self.presenting != presenting {
            self.presenting = presenting;
            self.drag = None;
            cx.notify();
        }
    }

    pub(crate) fn source(&self) -> SharedString {
        self.source.clone()
    }

    pub(crate) fn family_label(&self) -> Option<SharedString> {
        match &self.state {
            FileRenderState::Ready(card) => Some(card.family.clone()),
            FileRenderState::Failed(_) => Some(SharedString::from("Mermaid error")),
            FileRenderState::Pending => None,
        }
    }

    pub(crate) fn zoom_status(&self) -> Option<(f32, bool, bool)> {
        if !matches!(self.state, FileRenderState::Ready(_)) || self.display_image.is_none() {
            return None;
        }
        let frame = self.frame.get().filter(|f| f.fit > 0.0)?;
        let scale = self.scale.unwrap_or(frame.fit);
        let is_fitted = self.is_fitted(frame);
        let is_actual = !is_fitted && (scale - 1.0).abs() < FITTED_EPSILON;
        Some((scale, is_fitted, is_actual))
    }

    pub(crate) fn zoom_actual(&mut self, cx: &mut Context<Self>) {
        if let Some(frame) = self.frame.get()
            && frame.fit > 0.0
        {
            self.set_scale(frame, 1.0, Point::default(), cx);
        }
    }

    pub(crate) fn zoom_in(&mut self, cx: &mut Context<Self>) {
        if let Some(frame) = self.frame.get()
            && frame.fit > 0.0
        {
            let target = self.scale.unwrap_or(frame.fit) * INSPECTOR_ZOOM_STEP;
            self.set_scale(frame, target, Point::default(), cx);
        }
    }

    pub(crate) fn zoom_out(&mut self, cx: &mut Context<Self>) {
        if let Some(frame) = self.frame.get()
            && frame.fit > 0.0
        {
            let target = self.scale.unwrap_or(frame.fit) / INSPECTOR_ZOOM_STEP;
            self.set_scale(frame, target, Point::default(), cx);
        }
    }

    pub(crate) fn zoom_reset(&mut self, cx: &mut Context<Self>) {
        self.reset(cx);
    }

    fn end_drag(&mut self, _: &gpui_kit::MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.drag.take().is_some() {
            cx.notify();
        }
    }

    fn cancel_in_flight(&mut self) {
        self.render_generation = self.render_generation.wrapping_add(1);
        if let Some((_, token, _)) = self.in_flight.take() {
            token.cancel();
        }
    }

    fn release_images(&mut self, cx: &mut App) {
        self.display_image = None;
        if let Some(extra) = self.extra_image.take() {
            cx.drop_image(extra, None);
        }
        let previous = std::mem::replace(&mut self.state, FileRenderState::Pending);
        if let FileRenderState::Ready(card) = previous {
            cx.drop_image(card.image, None);
        }
    }

    fn renderer(&mut self, is_dark: bool) -> Arc<MermaidRenderer> {
        let slot = if is_dark {
            &mut self.dark_renderer
        } else {
            &mut self.light_renderer
        };
        Arc::clone(slot.get_or_insert_with(|| build_renderer(is_dark, Arc::clone(&self.metrics))))
    }

    fn ensure_rendered(&mut self, is_dark: bool, cx: &mut Context<Self>) {
        if self.path.is_none() {
            return;
        }
        if self.rendered_dark == Some(is_dark) {
            if self.in_flight.is_some() {
                self.cancel_in_flight();
            }
            return;
        }
        if self
            .in_flight
            .as_ref()
            .is_some_and(|(dark, token, _)| *dark == is_dark && !token.is_cancelled())
        {
            return;
        }
        self.cancel_in_flight();
        let generation = self.render_generation;
        let source = self.source.clone();
        let renderer = self.renderer(is_dark);
        let svg = self.svg.clone();
        let cancel = CancelToken::new();
        let task_cancel = cancel.clone();
        let check_cancel = cancel.clone();
        let task = cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    render_card_blocking(
                        source.as_ref(),
                        STANDALONE_CONTAINER_WIDTH,
                        &renderer,
                        &svg,
                        &task_cancel,
                    )
                })
                .await;
            let _alive = this.update(cx, |this, cx| {
                if this.render_generation != generation || check_cancel.is_cancelled() {
                    if let Ok(card) = result {
                        cx.drop_image(card.image, None);
                    }
                    return;
                }
                this.in_flight = None;
                this.apply_render(is_dark, result, cx);
            });
        });
        self.in_flight = Some((is_dark, cancel, task));
    }

    fn apply_render(
        &mut self,
        is_dark: bool,
        result: Result<RenderedCard, SharedString>,
        cx: &mut Context<Self>,
    ) {
        self.raster_task = None;
        self.pending_scale = None;
        self.release_images(cx);
        self.rendered_dark = Some(is_dark);
        self.raster_scale = 1.0;
        match result {
            Ok(card) => {
                self.display_image = Some(Arc::clone(&card.image));
                self.state = FileRenderState::Ready(card);
                if let Some(scale) = self.scale {
                    self.ensure_sharp_raster(scale, cx);
                }
            }
            Err(message) => {
                self.state = FileRenderState::Failed(message);
            }
        }
        cx.notify();
    }

    fn set_scale(
        &mut self,
        frame: InspectorFrame,
        scale: f32,
        anchor: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let old = self.scale.unwrap_or(frame.fit);
        let min_scale = frame.fit.min(INSPECTOR_MIN_SCALE);
        let max_scale = frame.fit.max(INSPECTOR_MAX_SCALE);
        let new = scale.clamp(min_scale, max_scale);
        let offset = frame.offset(self.pan, old);
        self.pan = frame.pan(anchor - (anchor - offset) * (new / old), new);
        self.scale = Some(new);
        self.ensure_sharp_raster(new, cx);
        cx.notify();
    }

    fn reset(&mut self, cx: &mut Context<Self>) {
        self.scale = None;
        self.pan = Point::default();
        self.drag = None;
        self.frame.set(None);
        cx.notify();
    }

    fn toggle_fit_actual(
        &mut self,
        frame: InspectorFrame,
        anchor: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        self.drag = None;
        if self.is_fitted(frame) {
            let target = if (frame.fit - 1.0).abs() > 0.01 {
                1.0
            } else {
                2.0
            };
            self.set_scale(frame, target, anchor, cx);
        } else {
            self.reset(cx);
        }
    }

    fn is_fitted(&self, frame: InspectorFrame) -> bool {
        self.scale
            .is_none_or(|s| (s - frame.fit).abs() < FITTED_EPSILON)
    }

    fn ensure_sharp_raster(&mut self, scale: f32, cx: &mut Context<Self>) {
        let FileRenderState::Ready(card) = &self.state else {
            return;
        };
        let bucket = raster_bucket(scale, card.width, card.height);
        if bucket <= self.raster_scale + 0.01
            || self
                .pending_scale
                .is_some_and(|pending| (pending - bucket).abs() < 0.01)
        {
            return;
        }
        self.pending_scale = Some(bucket);
        let parsed = Arc::clone(&card.parsed);
        let svg = self.svg.clone();
        self.raster_task = Some(cx.spawn(async move |this, cx| {
            let rendered = cx
                .background_spawn(async move {
                    svg.render_parsed(&parsed, SvgSize::ScaleFactor(bucket))
                })
                .await;
            let _alive = this.update(cx, |this, cx| {
                this.raster_task = None;
                this.pending_scale = None;
                if let Ok(image) = rendered {
                    if matches!(this.state, FileRenderState::Ready(_)) {
                        if let Some(prev) = this.extra_image.replace(Arc::clone(&image)) {
                            cx.drop_image(prev, None);
                        }
                        this.display_image = Some(image);
                        this.raster_scale = bucket;
                        cx.notify();
                    } else {
                        cx.drop_image(image, None);
                    }
                }
            });
        }));
    }
    fn render_ready(&self, card: &RenderedCard, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let name = self.name.clone();
        let Some(display_image) = self.display_image.clone() else {
            return div()
                .id("stage-mermaid")
                .test_support()
                .role(Role::Group)
                .aria_label(name)
                .size_full()
                .bg(theme.sidebar)
                .into_any_element();
        };
        let native = Size {
            width: px(card.width.max(1.0)),
            height: px(card.height.max(1.0)),
        };
        let family_aria: SharedString = format!("{} diagram", card.family).into();
        let entity = cx.entity();
        let zoom_scale = self.scale;
        let zoom_pan = self.pan;
        let is_dragging = self.drag.is_some();
        let presenting = self.presenting;
        let frame_slot = Rc::clone(&self.frame);
        let viewport_bounds = Rc::new(Cell::new(Bounds::default()));
        let measured = Rc::clone(&viewport_bounds);

        div()
            .on_children_prepainted(move |bounds, _, _| {
                if let Some(child) = bounds.first() {
                    measured.set(*child);
                }
            })
            .id("stage-mermaid")
            .test_support()
            .role(Role::Group)
            .aria_label(name)
            .size_full()
            .bg(theme.sidebar)
            .overflow_hidden()
            .child(container_query(move |size, window, cx| {
                let inset = if presenting { px(16.) } else { px(28.) };
                let inner = Size {
                    width: (size.width - inset * 2.).max(px(1.)),
                    height: (size.height - inset * 2.).max(px(1.)),
                };
                let fit = (inner.width / native.width)
                    .min(inner.height / native.height)
                    .min(1.0);
                let frame = InspectorFrame {
                    viewport: size,
                    native,
                    fit,
                };
                let prev_fit = frame_slot.get().map(|prev| prev.fit);
                frame_slot.set(Some(frame));
                if prev_fit.is_none_or(|prev| (prev - fit).abs() > 0.001) {
                    let weak = entity.downgrade();
                    cx.defer(move |cx| {
                        let _alive = weak.update(cx, |_, cx| cx.notify());
                    });
                }
                let scale = zoom_scale.unwrap_or(fit);
                let drawn = native.map(|axis| axis * scale);
                let origin = size.center() - drawn.center() + frame.offset(zoom_pan, scale);
                let can_pan = drawn.width > size.width || drawn.height > size.height;
                render_file_surface(
                    &entity,
                    FileSurfaceArgs {
                        frame,
                        origin,
                        drawn,
                        can_pan,
                        is_dragging,
                        viewport_bounds,
                        display_image,
                        family_aria,
                    },
                    window,
                )
            }))
            .into_any_element()
    }

    fn render_failed(&self, error: &SharedString, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let error_msg = error.clone();
        v_flex()
            .id("stage-mermaid")
            .test_support()
            .role(Role::Group)
            .aria_label(self.name.clone())
            .size_full()
            .bg(theme.background)
            .child(
                h_flex()
                    .id("stage-mermaid-error-bar")
                    .test_support()
                    .w_full()
                    .px_4()
                    .py_2()
                    .gap_2()
                    .items_center()
                    .bg(theme.danger.opacity(0.10))
                    .border_b_1()
                    .border_color(theme.danger.opacity(0.25))
                    .child(
                        Icon::new(Icons::TriangleAlert)
                            .xsmall()
                            .text_color(theme.danger),
                    )
                    .child(
                        div()
                            .id("stage-mermaid-error")
                            .test_support()
                            .role(Role::Alert)
                            .aria_label(error_msg.clone())
                            .text_xs()
                            .text_color(theme.danger)
                            .child(error_msg),
                    ),
            )
            .child(div().flex_1().min_h_0().w_full().child(render_source_block(
                0,
                &self.source,
                None,
                None,
                cx,
            )))
            .into_any_element()
    }
}

impl Render for MermaidFileView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().is_dark();
        self.ensure_rendered(is_dark, cx);
        match &self.state {
            FileRenderState::Ready(card) => {
                let card = card.clone();
                self.render_ready(&card, cx)
            }
            FileRenderState::Failed(error) => {
                let error = error.clone();
                self.render_failed(&error, cx)
            }
            FileRenderState::Pending => div()
                .id("stage-mermaid")
                .test_support()
                .role(Role::Group)
                .aria_label(self.name.clone())
                .size_full()
                .bg(cx.theme().sidebar)
                .into_any_element(),
        }
    }
}

struct FileSurfaceArgs {
    frame: InspectorFrame,
    origin: Point<Pixels>,
    drawn: Size<Pixels>,
    can_pan: bool,
    is_dragging: bool,
    viewport_bounds: Rc<Cell<Bounds<Pixels>>>,
    display_image: Arc<RenderImage>,
    family_aria: SharedString,
}

fn render_file_surface(
    entity: &Entity<MermaidFileView>,
    args: FileSurfaceArgs,
    window: &Window,
) -> impl IntoElement + use<> {
    let frame = args.frame;
    let fit = frame.fit;
    let can_pan = args.can_pan;
    let down_bounds = Rc::clone(&args.viewport_bounds);
    let scroll_bounds = Rc::clone(&args.viewport_bounds);
    div()
        .relative()
        .size_full()
        .overflow_hidden()
        .when(args.is_dragging, |el| el.cursor(CursorStyle::ClosedHand))
        .when(!args.is_dragging && can_pan, |el| {
            el.cursor(CursorStyle::OpenHand)
        })
        .on_mouse_down(
            MouseButton::Left,
            window.listener_for(entity, move |view, event: &MouseDownEvent, _, cx| {
                if event.click_count == 2 && fit > 0.0 {
                    view.toggle_fit_actual(frame, event.position - down_bounds.get().center(), cx);
                    return;
                }
                view.drag = can_pan.then_some(event.position);
                cx.notify();
            }),
        )
        .on_scroll(
            window.listener_for(entity, move |view, event: &ScrollEvent, _, cx| {
                let delta = event.delta.pixel_delta(px(32.)).y;
                if delta == px(0.) || fit <= 0.0 {
                    return;
                }
                let factor = 2_f32.powf(delta / px(128.));
                view.set_scale(
                    frame,
                    view.scale.unwrap_or(fit) * factor,
                    event.position - scroll_bounds.get().center(),
                    cx,
                );
                cx.stop_propagation();
            }),
        )
        .on_mouse_move(
            window.listener_for(entity, move |view, event: &MouseMoveEvent, _, cx| {
                if event.pressed_button != Some(MouseButton::Left) {
                    if view.drag.take().is_some() {
                        cx.notify();
                    }
                    return;
                }
                if let Some(last) = view.drag {
                    let current = view.scale.unwrap_or(fit);
                    let offset = frame.offset(view.pan, current);
                    view.pan = frame.pan(offset + (event.position - last), current);
                    view.drag = Some(event.position);
                    cx.notify();
                }
            }),
        )
        .on_mouse_up(
            MouseButton::Left,
            window.listener_for(entity, MermaidFileView::end_drag),
        )
        .on_mouse_up_out(
            MouseButton::Left,
            window.listener_for(entity, MermaidFileView::end_drag),
        )
        .child(
            div()
                .id("stage-mermaid-diagram")
                .test_support()
                .role(Role::Image)
                .aria_label(args.family_aria)
                .absolute()
                .left(args.origin.x)
                .top(args.origin.y)
                .w(args.drawn.width)
                .h(args.drawn.height)
                .child(
                    img(args.display_image)
                        .id("stage-mermaid-image")
                        .size_full()
                        .object_fit(ObjectFit::Contain),
                ),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui_kit::test]
    fn rest_while_render_pending_restarts_on_return(cx: &mut gpui_kit::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let path: Arc<Path> = dir.path().join("flow.mmd").into();
        std::fs::write(&path, "flowchart LR\nA[Start] --> B[End]\n").unwrap();
        let stamp = Stamp::of(&std::fs::metadata(&path).unwrap());
        let source = SharedString::from("flowchart LR\nA[Start] --> B[End]\n");

        let view = cx.new(MermaidFileView::new);
        view.update(cx, |v, cx| {
            v.show(&path, stamp, SharedString::from("flow.mmd"), &source, cx);
            v.ensure_rendered(false, cx);
            assert!(v.in_flight.is_some());
            assert_eq!(v.rendered_dark, None);
            v.rest(cx);
            assert!(v.in_flight.is_none());
            assert_eq!(v.rendered_dark, None);
            v.show(&path, stamp, SharedString::from("flow.mmd"), &source, cx);
            v.ensure_rendered(false, cx);
            assert!(v.in_flight.is_some());
        });
        cx.run_until_parked();
        view.read_with(cx, |v, _| {
            assert_eq!(v.rendered_dark, Some(false));
            assert_eq!(v.family_label().as_deref(), Some("Flowchart"));
        });
    }

    fn shown(cx: &mut gpui_kit::TestAppContext) -> (tempfile::TempDir, Entity<MermaidFileView>) {
        let dir = tempfile::tempdir().unwrap();
        let path: Arc<Path> = dir.path().join("flow.mmd").into();
        std::fs::write(&path, FLOW).unwrap();
        let view = cx.new(MermaidFileView::new);
        view.update(cx, |v, cx| {
            show_again(v, &path, cx);
            v.ensure_rendered(false, cx);
        });
        cx.run_until_parked();
        (dir, view)
    }

    fn show_again(view: &mut MermaidFileView, path: &Arc<Path>, cx: &mut Context<MermaidFileView>) {
        let stamp = Stamp::of(&std::fs::metadata(path).unwrap());
        let name = SharedString::from("flow.mmd");
        view.show(path, stamp, name, &SharedString::from(FLOW), cx);
    }

    const FLOW: &str = "flowchart LR\nA[Start] --> B[End]\n";

    #[gpui_kit::test]
    fn a_theme_changed_and_changed_back_draws_nothing_in_the_other(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let (_dir, view) = shown(cx);
        view.update(cx, |v, cx| {
            v.ensure_rendered(true, cx);
            v.ensure_rendered(false, cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |v, _| assert_eq!(v.rendered_dark, Some(false)));
    }

    #[gpui_kit::test]
    fn a_zoomed_diagram_left_before_it_sharpened_sharpens_on_return(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let (_dir, view) = shown(cx);
        view.update(cx, |v, cx| {
            v.scale = Some(4.0);
            v.ensure_sharp_raster(4.0, cx);
            v.rest(cx);
            let path = v.path.clone().unwrap();
            show_again(v, &path, cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |v, _| assert!(v.raster_scale > 1.0));
    }
}

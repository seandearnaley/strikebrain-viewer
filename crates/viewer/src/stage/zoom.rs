//! A fitted image opens centred. Manual zoom keeps the image point under
//! the pointer stationary wherever the edges of the image allow it.
//!
//! Keyboard zoom (`⌘+` / `⌘-` / `⌘0`), double-click `Fit ↔ 100%` toggle,
//! and the consolidated translucent bottom HUD (gallery index, zoom controls,
//! and image metadata) live here.

use std::cell::Cell;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use explorer::format_size;
use gpui_kit::assets::IconName as AssetIcon;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
};
use gpui_kit::{
    AnyElement, Context, DevicePixels, Entity, IntoElement, MouseButton, ObjectFit, Pixels, Point,
    Resource, Role, ScrollEvent, SharedString, Size, StyledImage as _, TestSupportExt as _, Window,
    container_query, div, img, point, prelude::*, px,
};

use crate::theme::TABULAR_FIGURES;

use super::{
    Content, File, Stage,
    render::{path_key, unsupported},
};

/// Multiplicative zoom factor for one keyboard or button step.
const ZOOM_STEP: f32 = 1.25;

#[derive(Clone, Debug, Default)]
pub(super) struct Zoom {
    /// Physical image pixels per display pixel are equal at 1.0.
    scale: Option<f32>,
    offset: Point<Pixels>,
    drag: Option<Point<Pixels>>,
    /// The most recently measured viewport/image frame, used by keyboard zoom.
    frame: Rc<Cell<Option<Frame>>>,
}

#[derive(Clone, Copy, Debug)]
struct Frame {
    viewport: Size<Pixels>,
    native: Size<Pixels>,
    fit: f32,
}

impl Frame {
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
        let offset = frame.constrain(self.offset, old);
        self.offset = frame.constrain(anchor - (anchor - offset) * (new / old), new);
        self.scale = Some(new);
    }

    fn reset(&mut self) {
        self.scale = None;
        self.offset = Point::default();
        self.drag = None;
    }

    fn is_fitted(&self, frame: Frame) -> bool {
        self.scale.is_none_or(|s| (s - frame.fit).abs() < 0.005)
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

#[derive(Clone)]
struct HudContext {
    path: Arc<Path>,
    position: Option<(usize, usize)>,
    back: Option<crate::StageView>,
    meta: SharedString,
}

impl Stage {
    fn can_zoom_image(&self) -> bool {
        matches!(self.content, Content::Image(..))
            && !self.asked.gallery
            && !self.asked.search
            && self.asked.folder.is_none()
    }

    fn is_atlas_active(&self) -> bool {
        self.asked.folder.is_some()
            && self.asked.folder_layout == crate::FolderLayout::Atlas
            && !self.asked.presenting
            && !self.asked.search
    }

    pub(crate) fn zoom_in(&mut self, cx: &mut Context<Self>) {
        if self.is_atlas_active() {
            self.atlas.update(cx, super::AtlasView::zoom_in);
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
        if self.is_atlas_active() {
            self.atlas.update(cx, super::AtlasView::zoom_out);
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
        if self.is_atlas_active() {
            self.atlas.update(cx, super::AtlasView::zoom_reset);
            return;
        }
        if !self.can_zoom_image() {
            return;
        }
        self.zoom.reset();
        cx.notify();
    }

    pub(super) fn has_image_hud(&self, window: &Window, cx: &Context<Self>) -> bool {
        if self.asked.presenting
            || self.asked.gallery
            || self.asked.search
            || self.asked.folder.is_some()
        {
            return false;
        }
        let Content::Image(file, _) = &self.content else {
            return false;
        };
        let resource = Resource::Path(Arc::clone(&file.path));
        self.images.read(cx).dimensions(&resource, window).is_some()
    }

    pub(super) fn render_image(
        &self,
        file: &File,
        len: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let resource = Resource::Path(Arc::clone(&file.path));
        let dimensions = self.images.read(cx).dimensions(&resource, window);
        let muted = cx.theme().muted_foreground;
        let name = file.name.clone();
        let picture = img(Arc::clone(&file.path))
            .image_cache(&self.images)
            .id(("image", path_key(&file.path)))
            .size_full()
            .object_fit(ObjectFit::Contain)
            .with_fallback(move || unsupported(name.clone(), Some(len), muted));
        let centre = Rc::new(Cell::new(Point::default()));
        let measured = Rc::clone(&centre);
        let viewport = div()
            .on_children_prepainted(move |bounds, _, _| {
                if let Some(child) = bounds.first() {
                    measured.set(child.center());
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
        let Some(dimensions) = dimensions else {
            return viewport.child(picture).into_any_element();
        };
        let density = window.scale_factor();
        let native = dimensions.to_pixels(density);
        let entity = cx.entity();
        let zoom_scale = self.zoom.scale;
        let zoom_offset = self.zoom.offset;
        let frame_slot = Rc::clone(&self.zoom.frame);
        let controls = !self.asked.presenting;
        let label = file.name.clone();
        let hud_context = HudContext {
            path: Arc::clone(&file.path),
            position: self.asked.position,
            back: self.asked.back,
            meta: format_image_meta(dimensions, &file.name, len),
        };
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
                let is_fitted = zoom_scale.is_none_or(|s| (s - fit).abs() < 0.005);
                let drawn = native.map(|axis| axis * scale);
                let origin = size.center() - drawn.center() + frame.constrain(zoom_offset, scale);
                let surface = Self::image_surface(frame, drawn, centre, window, &entity);
                surface
                    .child(picture_at(origin, drawn, label, picture))
                    .when(controls && fit > 0., |el| {
                        el.child(image_hud(
                            &entity,
                            frame,
                            scale,
                            is_fitted,
                            &hud_context,
                            window,
                            cx,
                        ))
                    })
            }))
            .into_any_element()
    }

    fn image_surface(
        frame: Frame,
        drawn: Size<Pixels>,
        centre: Rc<Cell<Point<Pixels>>>,
        window: &Window,
        entity: &Entity<Self>,
    ) -> gpui_kit::Div {
        let fit = frame.fit;
        let can_pan = drawn.width > frame.viewport.width || drawn.height > frame.viewport.height;
        let dbl_centre = Rc::clone(&centre);
        div()
            .relative()
            .size_full()
            .overflow_hidden()
            .when(can_pan, |el| el.cursor(gpui_kit::CursorStyle::OpenHand))
            .on_mouse_down(
                MouseButton::Left,
                window.listener_for(
                    entity,
                    move |stage, event: &gpui_kit::MouseDownEvent, _, cx| {
                        if event.click_count == 2 && fit > 0. {
                            stage
                                .zoom
                                .toggle_fit_actual(frame, event.position - dbl_centre.get());
                            cx.notify();
                            return;
                        }
                        stage.zoom.drag = can_pan.then_some(event.position);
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
                        event.position - centre.get(),
                    );
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .on_mouse_move(window.listener_for(
                entity,
                move |stage, event: &gpui_kit::MouseMoveEvent, _, cx| {
                    if event.pressed_button != Some(MouseButton::Left) {
                        stage.zoom.drag = None;
                        return;
                    }
                    if let Some(last) = stage.zoom.drag {
                        stage.zoom.offset = frame.constrain(
                            stage.zoom.offset + (event.position - last),
                            stage.zoom.scale.unwrap_or(fit),
                        );
                        stage.zoom.drag = Some(event.position);
                        cx.notify();
                    }
                },
            ))
    }
}

fn picture_at(
    origin: Point<Pixels>,
    drawn: Size<Pixels>,
    label: SharedString,
    picture: impl IntoElement,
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
}

fn hud_zoom_buttons(
    stage: &Entity<Stage>,
    frame: Frame,
    scale: f32,
    is_fitted: bool,
    window: &Window,
) -> Vec<Button> {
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
            !is_fitted && (scale - 1.).abs() < 0.005,
            Some(1.),
        ),
        (
            "zoom-in",
            "+".to_owned(),
            "Zoom in",
            false,
            Some(scale * ZOOM_STEP),
        ),
        (
            "zoom-fit",
            "Fit".to_owned(),
            "Fit image to window",
            is_fitted,
            None,
        ),
    ]
    .into_iter()
    .map(|(id, label, tip, selected, target)| {
        Button::new(id)
            .label(label)
            .small()
            .compact()
            .ghost()
            .selected(selected)
            .tooltip(tip)
            .accessibility_label(tip)
            .on_click(window.listener_for(stage, move |stage, _, _, cx| {
                if let Some(scale) = target {
                    stage.zoom.set_scale(frame, scale, Point::default());
                } else {
                    stage.zoom.reset();
                }
                cx.notify();
            }))
    })
    .collect()
}

/// Unified floating translucent bottom pill showing gallery position, zoom
/// controls, and crisp image metadata (`W × H · FMT · SIZE`).
fn image_hud(
    stage: &Entity<Stage>,
    frame: Frame,
    scale: f32,
    is_fitted: bool,
    info: &HudContext,
    window: &Window,
    cx: &gpui_kit::App,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let has_nav = info.back.is_some() || info.position.is_some();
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

    let similar_path = Arc::clone(&info.path);
    let find_similar = info.path.is_absolute().then(|| {
        Button::new("stage-find-similar")
            .icon(Icon::new(AssetIcon::Sparkles).text_color(theme.muted_foreground))
            .ghost()
            .compact()
            .small()
            .tooltip("Find Similar")
            .accessibility_label("Find Similar")
            .on_click(window.listener_for(stage, move |this, _, _, cx| {
                this.state
                    .update(cx, |s, cx| s.find_similar(similar_path.to_path_buf(), cx));
            }))
    });

    let pill = h_flex()
        .id("image-hud")
        .test_support()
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
        .children(back)
        .children(position)
        .when(has_nav, |row| row.child(divider()))
        .children(hud_zoom_buttons(stage, frame, scale, is_fitted, window))
        .when_some(find_similar, |row, btn| row.child(divider()).child(btn))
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

/// Formats crisp image metadata (`3840 × 2160 · PNG · 4.2 MB`).
fn format_image_meta(dimensions: Size<DevicePixels>, name: &str, len: u64) -> SharedString {
    let w = dimensions.width.0;
    let h = dimensions.height.0;
    let size = format_size(len);
    match image_format_label(name) {
        Some(fmt) => format!("{w} × {h} · {fmt} · {size}").into(),
        None => format!("{w} × {h} · {size}").into(),
    }
}

fn image_format_label(name: &str) -> Option<String> {
    let ext = Path::new(name).extension()?.to_str()?;
    if ext.is_empty() {
        return None;
    }
    let normalized = match ext.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => "JPEG".to_owned(),
        "tif" | "tiff" => "TIFF".to_owned(),
        other => other.to_ascii_uppercase(),
    };
    Some(normalized)
}

#[cfg(test)]
mod tests {
    use gpui_kit::{DevicePixels, Size};

    use super::{Frame, Zoom, format_image_meta};
    use gpui_kit::{Point, px, size};

    #[test]
    fn image_metadata_formats_dimensions_format_and_size() {
        let dims = Size {
            width: DevicePixels(3840),
            height: DevicePixels(2160),
        };
        assert_eq!(
            format_image_meta(dims, "hero.png", 4 * 1024 * 1024).as_ref(),
            "3840 × 2160 · PNG · 4.0 MB"
        );
        assert_eq!(
            format_image_meta(dims, "photo.jpg", 85 * 1024).as_ref(),
            "3840 × 2160 · JPEG · 85.0 KB"
        );
        assert_eq!(
            format_image_meta(dims, "untitled", 512).as_ref(),
            "3840 × 2160 · 512 B"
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
}

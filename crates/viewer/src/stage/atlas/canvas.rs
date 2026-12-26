//! GPU-native Semantic Atlas canvas renderer (`gpui_kit::canvas`) and
//! interactive pan/zoom/hover/select/HUD controls (`STR-71`).

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use explorer::HiddenFlags;
use gpui_kit::assets::IconName as Icons;
use gpui_kit::base::{Presence, Transition};
use gpui_kit::component::button::{Button, ButtonGroup, ButtonVariants as _};
use gpui_kit::component::slider::Slider;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Selectable as _, Sizable as _, ThemeStyled as _, h_flex,
};
use gpui_kit::{
    AnyElement, App, BorderStyle, Bounds, Context, Corners, CursorStyle, Edges, FontWeight, Hsla,
    IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    ObjectFit, ParentElement as _, PathBuilder, Pixels, Point, RenderImage, Role, ScrollEvent,
    SharedString, Size, Styled as _, TestSupportExt as _, Window, canvas, container_query, div,
    point, prelude::*, px, quad, size,
};

use super::compass::AtlasMode;
use super::{
    AtlasCamera, AtlasTool, AtlasView, DragState, INSPECTOR_OCCUPIED_PX, OVERLAY_INSET_PX,
    OVERLAY_MOTION_MS, THUMB_DETAIL_ZOOM, presence_opacity, scaled_popover_shadow,
};
use crate::explorer_panel::grouped;
use crate::search::MediaKind;
use crate::search::atlas::{AtlasLayout, ClusterHull, Point2D};
use crate::stage::gallery::thumbs::Look;
use crate::theme::{StoragePalette, TABULAR_FIGURES};

/// Snapshot passed into the GPU `canvas` paint closure for one frame.
struct PaintFrame {
    camera: AtlasCamera,
    mode: AtlasMode,
    layout: Arc<AtlasLayout>,
    /// By node, whether the sidebar's filter shows it.
    shown: Rc<[bool]>,
    /// The pictures of the nodes drawn with one.
    thumbs: HashMap<usize, Arc<RenderImage>>,
    hovered: Option<usize>,
    selected: Option<usize>,
    lasso_selected: HashSet<usize>,
    lasso_draft: Vec<Point2D>,
    geodesic_path: Vec<usize>,
    bridge_anchor: Option<usize>,
    drift_cutoff_ns: Option<i64>,
    drift_window_ns: i64,
    show_bridges: bool,
    palette: StoragePalette,
    primary: Hsla,
    info: Hsla,
    foreground: Hsla,
    muted: Hsla,
    card_bg: Hsla,
    is_dark: bool,
}

impl AtlasView {
    fn build_paint_frame(
        &mut self,
        detailed: &[(usize, Arc<Path>)],
        cx: &Context<Self>,
    ) -> PaintFrame {
        let shown = Rc::clone(&self.shown(cx).nodes);
        let thumbs = detailed
            .iter()
            .filter_map(|(ix, path)| Some((*ix, preview_image(self.thumbs.get(path))?)))
            .collect();
        let theme = cx.theme();

        let drift = self.drift_state(cx);
        PaintFrame {
            camera: self.camera,
            mode: self.compass.mode,
            layout: Arc::clone(&self.layout),
            shown,
            thumbs,
            hovered: self.hovered,
            selected: self.selected,
            lasso_selected: self.lasso_selected.clone(),
            lasso_draft: self.lasso_draft.clone(),
            geodesic_path: self.geodesic_path.clone(),
            bridge_anchor: self.bridge_anchor,
            drift_cutoff_ns: drift.map(|(cut, _, _, _)| cut),
            drift_window_ns: drift.map_or(1, |(_, win, _, _)| win),
            show_bridges: self.show_bridges,
            palette: StoragePalette::of(cx),
            primary: theme.primary,
            info: theme.info,
            foreground: theme.foreground,
            muted: theme.muted_foreground,
            card_bg: theme.popover,
            is_dark: theme.is_dark(),
        }
    }

    pub(super) fn render_canvas(
        &mut self,
        detailed: &[(usize, Arc<Path>)],
        inspector_progress: f32,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let entity = cx.entity();
        let frame = self.build_paint_frame(detailed, cx);

        let prepaint_slot = Rc::clone(&self.last_bounds);
        let gpu_canvas = canvas(
            move |bounds, _, _| {
                prepaint_slot.set(bounds);
                bounds
            },
            move |bounds, _, window, _| {
                paint_atlas(bounds, &frame, window);
            },
        )
        .size_full();

        // Laid out in the canvas's size as this frame gives it.
        let labels_of = entity.clone();
        let cluster_labels = container_query(move |size, _, cx| {
            let labels = labels_of.read(cx).render_cluster_labels(size, cx);
            div().size_full().children(labels)
        });
        let compass_poles = self.render_compass_pole_labels(inspector_progress, cx);
        let dragging = self.drag.is_some_and(|d| d.moved);
        let node_count = self.layout.nodes.len();
        let aria: SharedString = format!("Semantic Atlas ({} files)", grouped(node_count)).into();

        div()
            .id("atlas-canvas")
            .test_support()
            .track_focus(&self.canvas_focus)
            .role(Role::Group)
            .aria_label(aria)
            .relative()
            .size_full()
            .overflow_hidden()
            .cursor(
                if self.tool == AtlasTool::Lasso || !self.lasso_draft.is_empty() {
                    CursorStyle::Crosshair
                } else if dragging {
                    CursorStyle::ClosedHand
                } else if self.hovered.is_some() {
                    CursorStyle::PointingHand
                } else {
                    CursorStyle::OpenHand
                },
            )
            .on_hover(window.listener_for(&entity, |this, entered, _, cx| {
                if !entered {
                    this.set_hovered(None, cx);
                }
            }))
            .on_key_down(window.listener_for(&entity, Self::handle_key_down))
            .on_mouse_down(
                MouseButton::Left,
                window.listener_for(&entity, Self::handle_mouse_down),
            )
            .on_mouse_move(window.listener_for(&entity, Self::handle_mouse_move))
            .on_mouse_up(
                MouseButton::Left,
                window.listener_for(&entity, Self::handle_mouse_up),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                window.listener_for(&entity, Self::handle_mouse_up_out),
            )
            .on_scroll(window.listener_for(&entity, Self::handle_scroll))
            .child(gpu_canvas)
            .child(div().absolute().inset_0().child(cluster_labels))
            .children(compass_poles)
            .into_any_element()
    }

    /// Window-space bounding box of the rendered glyph or thumbnail card for node `idx`.
    pub(super) fn node_screen_bounds(&self, idx: usize) -> Option<Bounds<Pixels>> {
        let bounds = self.last_bounds.get();
        if bounds.size.width <= px(1.) || bounds.size.height <= px(1.) {
            return None;
        }
        let node = self.layout.nodes.get(idx)?;
        let center = self.camera.world_to_screen(node.pos, bounds);
        let half = if self.camera.zoom >= THUMB_DETAIL_ZOOM {
            thumb_half_size(self.camera.zoom) * 1.12
        } else {
            node_radius(self.camera.zoom) * 1.32 + 4.5
        };
        Some(Bounds::new(
            point(center.x - px(half), center.y - px(half)),
            size(px(half * 2.0), px(half * 2.0)),
        ))
    }

    fn handle_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.canvas_focus, cx);
        if self.tool == AtlasTool::Lasso || event.modifiers.shift {
            self.drag = None;
            let bounds = self.last_bounds.get();
            let world = self.camera.screen_to_world(event.position, bounds);
            self.lasso_draft = vec![world];
            cx.notify();
            return;
        }
        if event.click_count == 2
            && let Some(hit) = self.hit_test(event.position, cx)
        {
            self.drag = None;
            self.selected = Some(hit);
            self.open_node(hit, cx);
            return;
        }
        self.drag = Some(DragState {
            start: event.position,
            last: event.position,
            moved: false,
        });
    }

    fn handle_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.pressed_button == Some(MouseButton::Left) && !self.lasso_draft.is_empty() {
            let bounds = self.last_bounds.get();
            let world = self.camera.screen_to_world(event.position, bounds);
            let min_world = 4.0 / self.camera.scale_px(bounds).max(1e-3);
            if self
                .lasso_draft
                .last()
                .is_none_or(|prev| prev.dist_sq(world) >= min_world * min_world)
            {
                self.lasso_draft.push(world);
                cx.notify();
            }
            return;
        }
        if event.pressed_button == Some(MouseButton::Left)
            && let Some(mut drag) = self.drag
        {
            let delta = event.position - drag.last;
            let total = event.position - drag.start;
            if total.x.as_f32().hypot(total.y.as_f32()) >= 4.0 {
                drag.moved = true;
            }
            if drag.moved {
                self.camera.pan_by(delta, self.last_bounds.get());
                drag.last = event.position;
                self.drag = Some(drag);
                cx.notify();
                return;
            }
            self.drag = Some(drag);
            return;
        }
        self.drag = None;
        let hit = self.hit_test(event.position, cx);
        self.set_hovered(hit, cx);
    }

    fn handle_mouse_up(&mut self, event: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if !self.lasso_draft.is_empty() {
            let poly = std::mem::take(&mut self.lasso_draft);
            if poly.len() >= 3 {
                self.apply_lasso_polygon(&poly, cx);
            } else {
                cx.notify();
            }
            return;
        }
        // A press that began elsewhere is not the canvas's to end.
        let Some(drag) = self.drag.take() else {
            return;
        };
        if !drag.moved {
            let hit = self.hit_test(event.position, cx);
            self.select_node(hit, false, cx);
        }
    }

    fn handle_mouse_up_out(&mut self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if !self.lasso_draft.is_empty() {
            let poly = std::mem::take(&mut self.lasso_draft);
            if poly.len() >= 3 {
                self.apply_lasso_polygon(&poly, cx);
            } else {
                cx.notify();
            }
        }
        if self.drag.take().is_some() {
            cx.notify();
        }
    }

    fn handle_scroll(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let delta = event.delta.pixel_delta(px(32.)).y;
        if delta == px(0.) {
            return;
        }
        let factor = 2_f32.powf(delta / px(128.));
        let bounds = self.last_bounds.get();
        self.camera.zoom_at(factor, event.position, bounds);
        cx.stop_propagation();
        cx.notify();
    }

    fn handle_key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.modifiers.platform
            || event.keystroke.modifiers.control
            || event.keystroke.modifiers.alt
        {
            return;
        }
        match event.keystroke.key.as_str() {
            "right" | "down" => {
                self.step_keyboard_selection(true, cx);
                cx.stop_propagation();
            }
            "left" | "up" => {
                self.step_keyboard_selection(false, cx);
                cx.stop_propagation();
            }
            "enter" if self.open_selected_by_key(cx) => {
                cx.stop_propagation();
            }
            "space" if self.audition_selected_by_key(cx) => {
                cx.stop_propagation();
            }
            _ => {}
        }
    }

    pub(super) fn hit_test(&mut self, screen_pt: Point<Pixels>, cx: &App) -> Option<usize> {
        let bounds = self.last_bounds.get();
        if bounds.size.width <= px(1.) || bounds.size.height <= px(1.) {
            return None;
        }
        let world = self.camera.screen_to_world(screen_pt, bounds);
        let hit_px = if self.camera.zoom >= THUMB_DETAIL_ZOOM {
            thumb_half_size(self.camera.zoom) + 4.0
        } else {
            node_radius(self.camera.zoom) + 7.0
        };
        let radius_world = hit_px / self.camera.scale_px(bounds).max(1e-3);
        let shown = Rc::clone(&self.shown(cx).nodes);
        let drift_cutoff = self.drift_state(cx).map(|(cut, _, _, _)| cut);
        self.layout
            .quadtree
            .nearest_where(world, radius_world, |idx| {
                self.is_node_interactive(idx, &shown, drift_cutoff)
            })
            .map(|(idx, _)| idx)
    }

    /// The topics' names, where they are in a canvas of this size.
    fn render_cluster_labels(&self, size: Size<Pixels>, cx: &App) -> Vec<AnyElement> {
        // Hide cluster pills in Compass mode or when deeply zoomed into thumbnails.
        if self.compass.mode == AtlasMode::Compass
            || self.camera.zoom >= 5.0
            || self.layout.clusters.len() <= 1
        {
            return Vec::new();
        }
        let bounds = Bounds::new(Point::default(), size);
        let theme = cx.theme();
        let palette = StoragePalette::of(cx);
        self.layout
            .clusters
            .iter()
            .filter_map(|cluster| {
                let at = self.camera.world_to_screen(cluster.centroid, bounds);
                if at.x < px(16.)
                    || at.x > size.width - px(16.)
                    || at.y < px(16.)
                    || at.y > size.height - px(44.)
                {
                    return None;
                }
                let color = palette.item_color(HiddenFlags::NONE, cluster.id);
                let text: SharedString =
                    format!("{} · {}", cluster.label, grouped(cluster.count)).into();
                Some(
                    div()
                        .id(("atlas-cluster-label", cluster.id))
                        .test_support()
                        .absolute()
                        .left((at.x - px(52.)).max(px(8.)))
                        .top((at.y - px(12.)).max(px(8.)))
                        .px_2()
                        .py_0p5()
                        .rounded_full()
                        .bg(theme
                            .popover
                            .opacity(if theme.is_dark() { 0.78 } else { 0.86 }))
                        .border_1()
                        .border_color(color.opacity(0.45))
                        .text_size(px(10.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground.opacity(0.88))
                        .whitespace_nowrap()
                        .child(text)
                        .into_any_element(),
                )
            })
            .collect()
    }

    pub(super) fn render_hud_controls(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "clamped positive camera zoom maps to percentage integer"
        )]
        let zoom_pct: SharedString =
            format!("{}%", (self.camera.zoom * 100.0).round() as u32).into();
        let divider = || div().w(px(1.)).h_3p5().mx_1().bg(theme.border);
        let audition_icon = if self.hover_audition {
            Icons::Volume2
        } else {
            Icons::VolumeX
        };

        let pill =
            h_flex()
                .id("atlas-controls")
                .test_support()
                .occlude()
                .items_center()
                .gap_0p5()
                .px_2()
                .py_1()
                .popover_style(cx)
                .rounded_full_style(cx)
                .child(
                    Button::new("atlas-zoom-out")
                        .ghost()
                        .small()
                        .compact()
                        .icon(Icons::Minus)
                        .tooltip("Zoom out")
                        .accessibility_label("Zoom out")
                        .on_click(cx.listener(|this, _, _, cx| this.zoom_out(cx))),
                )
                .child(
                    div()
                        .id("atlas-zoom-label")
                        .test_support()
                        .role(Role::Label)
                        .aria_label(zoom_pct.clone())
                        .px_1()
                        .font_family(theme.mono_font_family.clone())
                        .font_features(TABULAR_FIGURES.clone())
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(zoom_pct),
                )
                .child(
                    Button::new("atlas-zoom-in")
                        .ghost()
                        .small()
                        .compact()
                        .icon(Icons::Plus)
                        .tooltip("Zoom in")
                        .accessibility_label("Zoom in")
                        .on_click(cx.listener(|this, _, _, cx| this.zoom_in(cx))),
                )
                .child(
                    Button::new("atlas-fit")
                        .ghost()
                        .small()
                        .compact()
                        .label("Fit")
                        .tooltip("Fit Atlas to viewport")
                        .accessibility_label("Fit Atlas to viewport")
                        .on_click(cx.listener(|this, _, _, cx| this.zoom_reset(cx))),
                )
                .child(divider())
                .child(
                    Button::new("atlas-hover-audition")
                        .ghost()
                        .small()
                        .compact()
                        .selected(self.hover_audition)
                        .icon(Icon::new(audition_icon).size_3p5().text_color(
                            if self.hover_audition {
                                theme.primary
                            } else {
                                theme.muted_foreground
                            },
                        ))
                        .label("Audition")
                        .tooltip("Audition audio on hover")
                        .accessibility_label("Audition audio on hover")
                        .toggled(self.hover_audition)
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_hover_audition(cx))),
                );

        div().absolute().bottom_3().left_3().child(pill)
    }

    pub(super) fn render_lasso_bar(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let active = !self.lasso_selected.is_empty();
        let sample = Presence::new("atlas-lasso-presence", active)
            .transition(Transition::new(Duration::from_millis(OVERLAY_MOTION_MS)))
            .sample(window, cx);
        if !sample.should_render() {
            return None;
        }
        let count = if active {
            self.lasso_selected.len()
        } else {
            self.last_lasso_count
        };
        if count == 0 {
            return None;
        }
        let theme = cx.theme();
        let count_text: SharedString = format!("{} selected", grouped(count)).into();
        let slide_y = px(8.0 * (1.0 - sample.progress));
        let pill = h_flex()
            .id("atlas-lasso-bar")
            .test_support()
            .when(active, InteractiveElement::occlude)
            .relative()
            .top(slide_y)
            .items_center()
            .gap_1p5()
            .px_2p5()
            .py_1()
            .popover_style(cx)
            .rounded_full_style(cx)
            .when(sample.progress < 0.999, |el| {
                el.opacity(presence_opacity(sample))
                    .shadow(scaled_popover_shadow(sample.progress.powi(3), cx))
            })
            .child(
                div()
                    .id("atlas-lasso-count")
                    .test_support()
                    .role(Role::Status)
                    .aria_label(count_text.clone())
                    .px_1()
                    .font_family(theme.mono_font_family.clone())
                    .font_features(TABULAR_FIGURES.clone())
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.foreground)
                    .child(count_text),
            )
            .child(
                Button::new("atlas-lasso-gallery")
                    .xsmall()
                    .primary()
                    .icon(Icons::LayoutGrid)
                    .label("Open Gallery")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.open_lasso_in_gallery(cx);
                    })),
            )
            .child(
                Button::new("atlas-lasso-pin")
                    .xsmall()
                    .outline()
                    .icon(Icons::Pin)
                    .label("Pin Smart View")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.pin_lasso_as_smart_view(cx);
                    })),
            )
            .child(
                Button::new("atlas-lasso-clear")
                    .xsmall()
                    .ghost()
                    .label("Clear")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.clear_lasso(cx);
                    })),
            );

        Some(
            div()
                .absolute()
                .bottom_3()
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(pill)
                .into_any_element(),
        )
    }

    pub(super) fn render_geodesic_bar(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let active = self.tells_storyboard();
        let sample = Presence::new("atlas-geodesic-presence", active)
            .transition(Transition::new(Duration::from_millis(OVERLAY_MOTION_MS)))
            .sample(window, cx);
        if !sample.should_render() {
            return None;
        }
        let theme = cx.theme();
        let count_text: SharedString = format!("{} steps", self.geodesic_path.len()).into();
        let mode = self.geodesic_mode;
        let slide_y = px(8.0 * (1.0 - sample.progress));
        let mode_switch = ButtonGroup::new("atlas-geodesic-mode")
            .xsmall()
            .compact()
            .child(
                Button::new("atlas-geodesic-slerp")
                    .label(crate::search::geodesic::GeodesicMode::Slerp.label())
                    .selected(mode == crate::search::geodesic::GeodesicMode::Slerp)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.set_geodesic_mode(crate::search::geodesic::GeodesicMode::Slerp, cx);
                    })),
            )
            .child(
                Button::new("atlas-geodesic-manifold")
                    .label(crate::search::geodesic::GeodesicMode::ShortestPath.label())
                    .selected(mode == crate::search::geodesic::GeodesicMode::ShortestPath)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.set_geodesic_mode(
                            crate::search::geodesic::GeodesicMode::ShortestPath,
                            cx,
                        );
                    })),
            );
        let pill = h_flex()
            .id("atlas-geodesic-bar")
            .test_support()
            .when(active, InteractiveElement::occlude)
            .relative()
            .top(slide_y)
            .items_center()
            .gap_1p5()
            .px_2p5()
            .py_1()
            .popover_style(cx)
            .rounded_full_style(cx)
            .when(sample.progress < 0.999, |el| {
                el.opacity(presence_opacity(sample))
                    .shadow(scaled_popover_shadow(sample.progress.powi(3), cx))
            })
            .child(Icon::new(Icons::Route).size_3p5().text_color(theme.primary))
            .child(
                div()
                    .id("atlas-geodesic-count")
                    .test_support()
                    .role(Role::Status)
                    .aria_label(count_text.clone())
                    .font_family(theme.mono_font_family.clone())
                    .font_features(TABULAR_FIGURES.clone())
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.foreground)
                    .child(count_text),
            )
            .child(mode_switch)
            .child(
                Button::new("atlas-geodesic-storyboard")
                    .xsmall()
                    .primary()
                    .icon(Icons::LayoutGrid)
                    .label("Open Storyboard")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.open_geodesic_storyboard(cx);
                    })),
            )
            .child(
                Button::new("atlas-geodesic-clear")
                    .xsmall()
                    .ghost()
                    .label("Clear")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.clear_geodesic(cx);
                    })),
            );
        Some(
            div()
                .absolute()
                .bottom_3()
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(pill)
                .into_any_element(),
        )
    }

    pub(super) fn render_drift_bar(
        &mut self,
        inspector_progress: f32,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let (cutoff_ns, _, visible, total) = self.drift_state(cx)?;
        let theme = cx.theme();
        let date_text: SharedString = format_date_ns(cutoff_ns).into();
        let count_text: SharedString = format!("{}/{}", grouped(visible), grouped(total)).into();
        let right = px(OVERLAY_INSET_PX + INSPECTOR_OCCUPIED_PX * inspector_progress);
        let pill = h_flex()
            .id("atlas-drift-bar")
            .test_support()
            .occlude()
            .items_center()
            .gap_2()
            .px_3()
            .py_1p5()
            .popover_style(cx)
            .rounded_full_style(cx)
            .child(Icon::new(Icons::Clock).size_3p5().text_color(theme.primary))
            .child(
                div()
                    .id("atlas-drift-date")
                    .test_support()
                    .role(Role::Status)
                    .aria_label(date_text.clone())
                    .font_family(theme.mono_font_family.clone())
                    .font_features(TABULAR_FIGURES.clone())
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.foreground)
                    .child(date_text),
            )
            .child(
                div()
                    .w(px(140.))
                    .child(Slider::new(&self.drift.slider).accessibility_label("Timeline")),
            )
            .child(
                div()
                    .id("atlas-drift-count")
                    .test_support()
                    .role(Role::Status)
                    .aria_label(count_text.clone())
                    .font_family(theme.mono_font_family.clone())
                    .font_features(TABULAR_FIGURES.clone())
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(count_text),
            );
        Some(
            div()
                .absolute()
                .bottom_3()
                .right(right)
                .child(pill)
                .into_any_element(),
        )
    }
}

fn format_date_ns(ns: i64) -> String {
    if let Ok(ts) = jiff::Timestamp::from_nanosecond(i128::from(ns)) {
        return ts
            .to_zoned_datetime(jiff::tz::TimeZone::system())
            .date()
            .to_string();
    }
    let secs = ns.div_euclid(1_000_000_000);
    let days = secs.div_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}")
}

// ---------------------------------------------------------------------------
// Direct GPU Paint Routines
// ---------------------------------------------------------------------------

fn paint_atlas(bounds: Bounds<Pixels>, frame: &PaintFrame, window: &mut Window) {
    if bounds.size.width <= px(1.) || bounds.size.height <= px(1.) {
        return;
    }

    paint_dot_grid(bounds, frame, window);
    match frame.mode {
        AtlasMode::Atlas => paint_cluster_hulls(bounds, frame, window),
        AtlasMode::Compass => paint_compass_axes(bounds, frame, window),
    }
    if frame.show_bridges {
        paint_cross_modal_bridges(bounds, frame, window);
    }
    paint_focus_neighbors(bounds, frame, window);
    if frame.geodesic_path.len() >= 2 {
        paint_geodesic_trail(bounds, frame, window);
    }
    paint_nodes(bounds, frame, window);
    if !frame.lasso_draft.is_empty() {
        paint_lasso_draft(bounds, frame, window);
    }
}

fn paint_geodesic_trail(bounds: Bounds<Pixels>, frame: &PaintFrame, window: &mut Window) {
    let pts: Vec<Point<Pixels>> = frame
        .geodesic_path
        .iter()
        .filter_map(|&idx| frame.layout.nodes.get(idx))
        .map(|node| frame.camera.world_to_screen(node.pos, bounds))
        .collect();
    if pts.len() < 2 {
        return;
    }
    let mut glow = PathBuilder::stroke(px(5.0));
    glow.move_to(pts[0]);
    for &p in &pts[1..] {
        glow.line_to(p);
    }
    if let Ok(path) = glow.build() {
        window.paint_path(path, frame.primary.opacity(0.24));
    }
    let mut line = PathBuilder::stroke(px(2.2));
    line.move_to(pts[0]);
    for &p in &pts[1..] {
        line.line_to(p);
    }
    if let Ok(path) = line.build() {
        window.paint_path(path, frame.primary.opacity(0.92));
    }
    for &p in &pts {
        let r = 8.0_f32;
        window.paint_quad(quad(
            Bounds::new(
                point(p.x - px(r), p.y - px(r)),
                size(px(r * 2.0), px(r * 2.0)),
            ),
            Corners::all(px(r)),
            frame.primary.opacity(0.22),
            Edges::all(px(1.8)),
            frame.primary,
            BorderStyle::Solid,
        ));
    }
}

/// Paints gossamer semantic constellation rays from the hovered or selected node
/// to its top nearest neighbors directly on the GPU canvas.
fn paint_focus_neighbors(bounds: Bounds<Pixels>, frame: &PaintFrame, window: &mut Window) {
    let Some(src) = frame.hovered.or(frame.selected) else {
        return;
    };
    let (Some(src_node), Some(neighbors)) =
        (frame.layout.nodes.get(src), frame.layout.neighbors.get(src))
    else {
        return;
    };
    let from = frame.camera.world_to_screen(src_node.pos, bounds);
    let alphas = [0.34_f32, 0.24, 0.16, 0.10];
    for (&(dst, _), alpha) in neighbors.iter().zip(alphas) {
        let Some(dst_node) = frame.layout.nodes.get(dst) else {
            continue;
        };
        let to = frame.camera.world_to_screen(dst_node.pos, bounds);
        let mut pb = PathBuilder::stroke(px(1.0));
        pb.move_to(from);
        pb.line_to(to);
        if let Ok(path) = pb.build() {
            window.paint_path(path, frame.primary.opacity(alpha));
        }
    }
}

fn paint_cross_modal_bridges(bounds: Bounds<Pixels>, frame: &PaintFrame, window: &mut Window) {
    let focused = frame.hovered.or(frame.selected);
    let mut drawn: HashSet<(usize, usize)> = HashSet::new();

    if let Some(src) = focused
        && let Some(src_node) = frame.layout.nodes.get(src)
        && let Some(neighbors) = frame.layout.neighbors.get(src)
    {
        for &(dst, score) in neighbors {
            if score < 0.45 {
                continue;
            }
            let Some(dst_node) = frame.layout.nodes.get(dst) else {
                continue;
            };
            if src_node.kind == dst_node.kind {
                continue;
            }
            let key = if src < dst { (src, dst) } else { (dst, src) };
            if drawn.insert(key) {
                paint_bridge_arc(
                    frame.camera.world_to_screen(src_node.pos, bounds),
                    frame.camera.world_to_screen(dst_node.pos, bounds),
                    px(1.8),
                    frame.primary.opacity(0.78),
                    window,
                );
            }
        }
    }

    let base_alpha = if focused.is_some() { 0.24 } else { 0.46 };
    for bridge in &frame.layout.bridges {
        let key = if bridge.src < bridge.dst {
            (bridge.src, bridge.dst)
        } else {
            (bridge.dst, bridge.src)
        };
        if !drawn.insert(key) {
            continue;
        }
        let (Some(a), Some(b)) = (
            frame.layout.nodes.get(bridge.src),
            frame.layout.nodes.get(bridge.dst),
        ) else {
            continue;
        };
        let strength = ((bridge.score - 0.5) * 1.4).clamp(0.4, 1.0);
        paint_bridge_arc(
            frame.camera.world_to_screen(a.pos, bounds),
            frame.camera.world_to_screen(b.pos, bounds),
            px(1.25),
            frame.info.opacity(base_alpha * strength),
            window,
        );
    }
}

fn paint_bridge_arc(
    from: Point<Pixels>,
    to: Point<Pixels>,
    width: Pixels,
    color: Hsla,
    window: &mut Window,
) {
    let dx = to.x.as_f32() - from.x.as_f32();
    let dy = to.y.as_f32() - from.y.as_f32();
    let len = dx.hypot(dy);
    if len < 4.0 {
        return;
    }
    let mid_x = f32::midpoint(from.x.as_f32(), to.x.as_f32());
    let mid_y = f32::midpoint(from.y.as_f32(), to.y.as_f32());
    let bow = (len * 0.16).clamp(8.0, 64.0);
    let ctrl = point(px(mid_x - (dy / len) * bow), px(mid_y + (dx / len) * bow));

    let mut pb = PathBuilder::stroke(width);
    pb.move_to(from);
    pb.curve_to(to, ctrl);
    if let Ok(path) = pb.build() {
        window.paint_path(path, color);
    }
}

fn paint_lasso_draft(bounds: Bounds<Pixels>, frame: &PaintFrame, window: &mut Window) {
    let screen_pts: Vec<Point<Pixels>> = frame
        .lasso_draft
        .iter()
        .map(|&p| frame.camera.world_to_screen(p, bounds))
        .collect();
    if screen_pts.len() >= 3 {
        let mut fill = PathBuilder::fill();
        fill.add_polygon(&screen_pts, true);
        if let Ok(path) = fill.build() {
            window.paint_path(path, frame.primary.opacity(0.14));
        }
    }
    if screen_pts.len() >= 2 {
        let mut stroke = PathBuilder::stroke(px(1.8)).dash_array(&[px(6.0), px(4.0)]);
        stroke.add_polygon(&screen_pts, screen_pts.len() >= 3);
        if let Ok(path) = stroke.build() {
            window.paint_path(path, frame.primary.opacity(0.9));
        }
    }
}

fn paint_compass_axes(bounds: Bounds<Pixels>, frame: &PaintFrame, window: &mut Window) {
    let origin = frame.camera.world_to_screen(Point2D::new(0.0, 0.0), bounds);
    let left = bounds.origin.x;
    let right = bounds.origin.x + bounds.size.width;
    let top = bounds.origin.y;
    let bottom = bounds.origin.y + bounds.size.height;

    let guide_color = frame.muted.opacity(if frame.is_dark { 0.16 } else { 0.20 });
    for tick in [-0.5_f32, 0.5_f32] {
        let p = frame
            .camera
            .world_to_screen(Point2D::new(tick, tick), bounds);
        let mut vx = PathBuilder::stroke(px(1.0)).dash_array(&[px(4.0), px(4.0)]);
        vx.move_to(point(p.x, top));
        vx.line_to(point(p.x, bottom));
        if let Ok(path) = vx.build() {
            window.paint_path(path, guide_color);
        }
        let mut hy = PathBuilder::stroke(px(1.0)).dash_array(&[px(4.0), px(4.0)]);
        hy.move_to(point(left, p.y));
        hy.line_to(point(right, p.y));
        if let Ok(path) = hy.build() {
            window.paint_path(path, guide_color);
        }
    }

    let axis_color = frame
        .primary
        .opacity(if frame.is_dark { 0.42 } else { 0.36 });
    let mut x_axis = PathBuilder::stroke(px(1.5));
    x_axis.move_to(point(left, origin.y));
    x_axis.line_to(point(right, origin.y));
    if let Ok(path) = x_axis.build() {
        window.paint_path(path, axis_color);
    }
    let mut y_axis = PathBuilder::stroke(px(1.5));
    y_axis.move_to(point(origin.x, top));
    y_axis.line_to(point(origin.x, bottom));
    if let Ok(path) = y_axis.build() {
        window.paint_path(path, axis_color);
    }
}

fn paint_dot_grid(bounds: Bounds<Pixels>, frame: &PaintFrame, window: &mut Window) {
    let step = (44.0 * frame.camera.zoom.clamp(0.75, 2.5)).clamp(28.0, 96.0);
    let scale = frame.camera.scale_px(bounds);
    let offset_x = (-frame.camera.center.x * scale).rem_euclid(step);
    let offset_y = (frame.camera.center.y * scale).rem_euclid(step);
    let dot_color = frame.muted.opacity(if frame.is_dark { 0.14 } else { 0.18 });
    let x0 = bounds.origin.x.as_f32() + offset_x;
    let y0 = bounds.origin.y.as_f32() + offset_y;
    let x_end = bounds.origin.x.as_f32() + bounds.size.width.as_f32();
    let y_end = bounds.origin.y.as_f32() + bounds.size.height.as_f32();

    let mut y = y0;
    while y < y_end {
        let mut x = x0;
        while x < x_end {
            window.paint_quad(quad(
                Bounds::new(point(px(x - 1.0), px(y - 1.0)), size(px(2.0), px(2.0))),
                Corners::all(px(1.0)),
                dot_color,
                Edges::all(px(0.0)),
                gpui_kit::transparent_black(),
                BorderStyle::Solid,
            ));
            x += step;
        }
        y += step;
    }
}

fn paint_cluster_hulls(bounds: Bounds<Pixels>, frame: &PaintFrame, window: &mut Window) {
    if frame.layout.clusters.len() <= 1 {
        return;
    }
    for hull in &frame.layout.clusters {
        paint_one_hull(bounds, frame, hull, window);
    }
}

fn paint_one_hull(
    bounds: Bounds<Pixels>,
    frame: &PaintFrame,
    hull: &ClusterHull,
    window: &mut Window,
) {
    if hull.polygon.len() < 3 {
        return;
    }
    let color = frame.palette.item_color(HiddenFlags::NONE, hull.id);
    let pad = 22.0 / frame.camera.scale_px(bounds).max(1e-3);
    let screen_pts: Vec<Point<Pixels>> = hull
        .polygon
        .iter()
        .map(|&v| {
            let dx = v.x - hull.centroid.x;
            let dy = v.y - hull.centroid.y;
            let len = dx.hypot(dy).max(1e-4);
            let expanded = Point2D::new(v.x + (dx / len) * pad, v.y + (dy / len) * pad);
            frame.camera.world_to_screen(expanded, bounds)
        })
        .collect();

    let mut fill_builder = PathBuilder::fill();
    fill_builder.add_polygon(&screen_pts, true);
    if let Ok(path) = fill_builder.build() {
        window.paint_path(path, color.opacity(if frame.is_dark { 0.09 } else { 0.08 }));
    }

    let mut stroke_builder = PathBuilder::stroke(px(1.2));
    stroke_builder.add_polygon(&screen_pts, true);
    if let Ok(path) = stroke_builder.build() {
        window.paint_path(path, color.opacity(0.28));
    }
}

fn paint_nodes(bounds: Bounds<Pixels>, frame: &PaintFrame, window: &mut Window) {
    let pad_px = if frame.camera.zoom >= THUMB_DETAIL_ZOOM {
        thumb_half_size(frame.camera.zoom) + 12.0
    } else {
        node_radius(frame.camera.zoom) + 12.0
    };
    let (min_x, min_y, max_x, max_y) = frame.camera.visible_world_rect(bounds, pad_px);
    let mut visible = Vec::new();
    frame
        .layout
        .quadtree
        .query_rect(min_x, min_y, max_x, max_y, &mut visible);

    // Paint normal nodes first, then lasso/selected, then hovered so active focus stays crisp on top.
    for &idx in &visible {
        if Some(idx) == frame.selected || Some(idx) == frame.hovered {
            continue;
        }
        let lassoed = frame.lasso_selected.contains(&idx);
        paint_single_node(bounds, frame, idx, lassoed, false, window);
    }
    if let Some(sel) = frame.selected
        && Some(sel) != frame.hovered
        && sel < frame.layout.nodes.len()
    {
        paint_single_node(bounds, frame, sel, true, false, window);
    }
    if let Some(hov) = frame.hovered
        && hov < frame.layout.nodes.len()
    {
        paint_single_node(
            bounds,
            frame,
            hov,
            Some(hov) == frame.selected,
            true,
            window,
        );
    }
}

fn paint_single_node(
    bounds: Bounds<Pixels>,
    frame: &PaintFrame,
    idx: usize,
    selected: bool,
    hovered: bool,
    window: &mut Window,
) {
    let node = &frame.layout.nodes[idx];
    let matched = frame.shown.get(idx).copied().unwrap_or(true);
    let in_time = frame.drift_cutoff_ns.is_none_or(|cut| node.modified <= cut);
    let on_frontier = frame.drift_cutoff_ns.is_some_and(|cut| {
        node.modified <= cut && cut.saturating_sub(node.modified) <= frame.drift_window_ns
    });
    let on_geodesic = frame.bridge_anchor == Some(idx) || frame.geodesic_path.contains(&idx);
    let alpha = if !matched {
        0.15
    } else if !in_time {
        0.10
    } else {
        1.0
    };
    let center = frame.camera.world_to_screen(node.pos, bounds);
    let cluster_color = frame.palette.item_color(HiddenFlags::NONE, node.cluster_id);

    // Level-of-detail: paint decoded GPU thumbnail card when zoomed in past detail threshold.
    if let Some(image) = frame.thumbs.get(&idx) {
        paint_thumb_card(
            center,
            thumb_half_size(frame.camera.zoom),
            Arc::clone(image),
            cluster_color,
            frame,
            selected,
            hovered,
            alpha,
            window,
        );
        return;
    }

    let radius = node_radius(frame.camera.zoom)
        * if hovered {
            1.32
        } else if selected {
            1.2
        } else {
            1.0
        };
    let fill = cluster_color.opacity(0.92 * alpha);
    let border = if hovered || selected {
        frame.primary
    } else {
        frame.foreground.opacity(0.28 * alpha)
    };
    let border_w = if hovered || selected {
        px(2.0)
    } else {
        px(1.0)
    };

    if hovered || selected || on_geodesic || on_frontier {
        let halo_r = radius + 4.5;
        window.paint_quad(quad(
            Bounds::new(
                point(center.x - px(halo_r), center.y - px(halo_r)),
                size(px(halo_r * 2.0), px(halo_r * 2.0)),
            ),
            Corners::all(px(halo_r)),
            frame
                .primary
                .opacity(if hovered || on_geodesic { 0.24 } else { 0.14 }),
            Edges::all(px(1.5)),
            frame
                .primary
                .opacity(if hovered || selected || on_geodesic {
                    0.85
                } else {
                    0.55
                }),
            BorderStyle::Solid,
        ));
    }

    paint_modality_glyph(node.kind, center, radius, fill, border, border_w, window);
}

fn paint_modality_glyph(
    kind: MediaKind,
    center: Point<Pixels>,
    radius: f32,
    fill: Hsla,
    border: Hsla,
    border_w: Pixels,
    window: &mut Window,
) {
    match kind {
        MediaKind::Image => {
            window.paint_quad(quad(
                Bounds::new(
                    point(center.x - px(radius), center.y - px(radius)),
                    size(px(radius * 2.0), px(radius * 2.0)),
                ),
                Corners::all(px(radius)),
                fill,
                Edges::all(border_w),
                border,
                BorderStyle::Solid,
            ));
        }
        MediaKind::Audio => {
            let r = radius * 1.18;
            let diamond = [
                point(center.x, center.y - px(r)),
                point(center.x + px(r), center.y),
                point(center.x, center.y + px(r)),
                point(center.x - px(r), center.y),
            ];
            let mut pb = PathBuilder::fill();
            pb.add_polygon(&diamond, true);
            if let Ok(path) = pb.build() {
                window.paint_path(path, fill);
            }
            let mut sb = PathBuilder::stroke(border_w);
            sb.add_polygon(&diamond, true);
            if let Ok(path) = sb.build() {
                window.paint_path(path, border);
            }
        }
        MediaKind::Video => {
            let half_w = radius * 1.4;
            let half_h = radius * 0.88;
            window.paint_quad(quad(
                Bounds::new(
                    point(center.x - px(half_w), center.y - px(half_h)),
                    size(px(half_w * 2.0), px(half_h * 2.0)),
                ),
                Corners::all(px(half_h * 0.7)),
                fill,
                Edges::all(border_w),
                border,
                BorderStyle::Solid,
            ));
        }
        MediaKind::Text => {
            let side = radius * 1.75;
            let half = side * 0.5;
            window.paint_quad(quad(
                Bounds::new(
                    point(center.x - px(half), center.y - px(half)),
                    size(px(side), px(side)),
                ),
                Corners::all(px(radius * 0.35)),
                fill,
                Edges::all(border_w),
                border,
                BorderStyle::Solid,
            ));
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "GPU paint helper receives pre-resolved card metrics and frame palette"
)]
fn paint_thumb_card(
    center: Point<Pixels>,
    half: f32,
    image: Arc<RenderImage>,
    cluster_color: Hsla,
    frame: &PaintFrame,
    selected: bool,
    hovered: bool,
    alpha: f32,
    window: &mut Window,
) {
    let scale = if hovered {
        1.12
    } else if selected {
        1.06
    } else {
        1.0
    };
    let h = half * scale;
    let card_bounds = Bounds::new(
        point(center.x - px(h), center.y - px(h)),
        size(px(h * 2.0), px(h * 2.0)),
    );
    let border_color = if hovered || selected {
        frame.primary
    } else {
        cluster_color.opacity(0.75 * alpha)
    };
    let border_w = if hovered || selected {
        px(2.2)
    } else {
        px(1.2)
    };
    window.paint_quad(quad(
        card_bounds,
        Corners::all(px(6.0)),
        frame.card_bg.opacity(0.95 * alpha),
        Edges::all(border_w),
        border_color,
        BorderStyle::Solid,
    ));

    let pad = 2.5;
    let inner = Bounds::new(
        point(
            card_bounds.origin.x + px(pad),
            card_bounds.origin.y + px(pad),
        ),
        size(
            (card_bounds.size.width - px(pad * 2.0)).max(px(1.0)),
            (card_bounds.size.height - px(pad * 2.0)).max(px(1.0)),
        ),
    );
    let fitted = ObjectFit::Contain.get_bounds(inner, image.size(0));
    let corners = Corners::all(px(4.0));
    let _painted = window.paint_image(fitted, fitted, corners, image, 0, alpha < 0.5);
}

fn node_radius(zoom: f32) -> f32 {
    (5.5 + zoom.ln_1p() * 2.4).clamp(5.0, 12.0)
}

fn thumb_half_size(zoom: f32) -> f32 {
    (16.0 + (zoom - THUMB_DETAIL_ZOOM).max(0.0) * 5.2).clamp(16.0, 44.0)
}

fn preview_image(look: Option<Look>) -> Option<Arc<RenderImage>> {
    match look {
        Some(Look::Picture(img) | Look::Audio { image: img, .. }) => Some(img),
        Some(Look::Video { frames, .. }) => frames.into_iter().next(),
        _ => None,
    }
}

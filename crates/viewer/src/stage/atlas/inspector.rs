//! Floating overlaid Semantic Atlas inspector card and non-occluding
//! near-node Hover Peek popover (`STR-71`, `STR-81`).

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use explorer::format_size;
use gpui_kit::assets::IconName as Icons;
use gpui_kit::base::{
    Align, POPUP_PRIORITY, Placement, Positioner, Presence, PresenceSample, Transition,
};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, ThemeStyled as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, Context, FontWeight, InteractiveElement as _, IntoElement, ObjectFit,
    ParentElement as _, Role, SharedString, StatefulInteractiveElement as _, Styled as _,
    StyledImage as _, TestSupportExt as _, Window, deferred, div, img, prelude::*, px,
};

use super::compass::CompassPole;
use super::{
    AtlasView, HOVER_MOTION_MS, INSPECTOR_WIDTH_PX, OVERLAY_INSET_PX, file_name, presence_opacity,
    scaled_popover_shadow,
};
use crate::menus::{REVEAL, REVEAL_SHORT};
use crate::row::file_icon;
use crate::search::MediaKind;
use crate::stage::gallery::thumbs::Look;
use crate::theme::TABULAR_FIGURES;

/// Width of the non-occluding near-node Hover Peek card in logical pixels.
const HOVER_PEEK_WIDTH_PX: f32 = 216.0;

impl AtlasView {
    /// Floating right-side Inspector card overlaid over the canvas with zero layout shift.
    pub(super) fn render_inspector_overlay(
        &mut self,
        sample: PresenceSample,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        if !sample.should_render() {
            return None;
        }
        let is_open = self.active_inspector_index().is_some();
        let idx = self
            .active_inspector_index()
            .or(self.last_inspector_node)
            .filter(|&i| i < self.layout.nodes.len())?;
        let node = self.layout.nodes.get(idx)?.clone();
        let theme = cx.theme();
        let name: SharedString = file_name(&node.path).into();
        let rel = self.relative_label(&node.path);
        let ext = node
            .path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_owned();
        let meta: SharedString =
            format!("{} · {}", kind_label(node.kind), format_size(node.size)).into();
        let cluster_name: Option<SharedString> = self
            .layout
            .clusters
            .iter()
            .find(|c| c.id == node.cluster_id)
            .map(|c| c.label.clone().into());
        let path_arc: Arc<Path> = node.path.as_path().into();
        let look = self.thumbs.get(&path_arc);
        let is_audio = node.kind == MediaKind::Audio;
        let playing = self.audio_engine.is_playing_path(&node.path);
        let audio_path = path_arc;
        let reveal_path = node.path;

        let actions = render_inspector_actions(
            idx,
            is_audio,
            playing,
            self.bridge_anchor,
            audio_path,
            reveal_path,
            cx,
        );
        let compass_pins = render_compass_pole_pins(idx, cx);
        let neighbors = self.render_neighbors_list(idx, cx);

        let slide_x = 16.0 * (1.0 - sample.progress);
        let header = render_inspector_header(&ext, meta, cx);

        Some(
            v_flex()
                .id("atlas-inspector")
                .test_support()
                .role(Role::Region)
                .aria_label(name.clone())
                .when(is_open, InteractiveElement::occlude)
                .absolute()
                .top(px(OVERLAY_INSET_PX))
                .bottom(px(OVERLAY_INSET_PX))
                .right(px(OVERLAY_INSET_PX - slide_x))
                .w(px(INSPECTOR_WIDTH_PX))
                .popover_style(cx)
                .rounded(theme.radius_lg)
                .overflow_hidden()
                .when(sample.progress < 0.999, |el| {
                    el.opacity(presence_opacity(sample))
                        .shadow(scaled_popover_shadow(sample.progress.powi(3), cx))
                })
                .child(header)
                .child(
                    div().flex_1().min_h_0().w_full().overflow_hidden().child(
                        v_flex()
                            .size_full()
                            .overflow_y_scrollbar()
                            .p_3()
                            .gap_3()
                            .child(render_preview(look, &ext, cx))
                            .child(render_inspector_meta(name, rel, cluster_name, cx))
                            .child(actions)
                            .child(compass_pins)
                            .children(neighbors),
                    ),
                )
                .into_any_element(),
        )
    }

    /// Lightweight, non-occluding Hover Peek card anchored cleanly beside the hovered node
    /// via GPUI Kit's canonical [`Positioner::side`].
    pub(super) fn render_hover_peek_overlay(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let active_hover = self.hover_peek_index();
        let sample = Presence::new("atlas-hover-peek-presence", active_hover.is_some())
            .transition(Transition::new(Duration::from_millis(HOVER_MOTION_MS)))
            .sample(window, cx);
        if !sample.should_render() {
            return None;
        }
        let idx = active_hover
            .or(self.last_hover_node)
            .filter(|&i| i < self.layout.nodes.len())?;
        let node_bounds = self.node_screen_bounds(idx)?;
        let node = self.layout.nodes.get(idx)?;
        let name: SharedString = file_name(&node.path).into();
        let ext = node
            .path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_owned();
        let meta: SharedString =
            format!("{} · {}", kind_label(node.kind), format_size(node.size)).into();
        let cluster_name: Option<SharedString> = self
            .layout
            .clusters
            .iter()
            .find(|c| c.id == node.cluster_id)
            .map(|c| c.label.clone().into());
        let path_arc: Arc<Path> = node.path.as_path().into();
        let look = self.thumbs.get(&path_arc);
        let playing =
            node.kind == MediaKind::Audio && self.audio_engine.is_playing_path(&node.path);

        let card =
            render_hover_peek_card(sample, look, &ext, name, meta, cluster_name, playing, cx);

        Some(
            deferred(
                Positioner::side(node_bounds)
                    .placement(Placement::Top)
                    .align(Align::Center)
                    .offset(px(14.))
                    .margin(px(OVERLAY_INSET_PX))
                    .child(card),
            )
            .with_priority(POPUP_PRIORITY)
            .into_any_element(),
        )
    }

    fn render_neighbors_list(&self, idx: usize, cx: &Context<Self>) -> Option<AnyElement> {
        let list = self.layout.neighbors.get(idx)?;
        if list.is_empty() {
            return None;
        }
        let theme = cx.theme();
        let hover_bg = theme.muted;
        let rows: Vec<AnyElement> = list
            .iter()
            .take(6)
            .enumerate()
            .filter_map(|(rank, &(nb_idx, score))| {
                let nb = self.layout.nodes.get(nb_idx)?;
                let name: SharedString = file_name(&nb.path).into();
                let ext = nb
                    .path
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or_default();
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "clamped cosine score maps cleanly to percentage"
                )]
                let pct: SharedString = {
                    let c = score.clamp(0.0, 1.0);
                    let n = if c >= 0.9999 {
                        100
                    } else {
                        ((c * 100.0).floor() as u8).min(99)
                    };
                    format!("{n}%").into()
                };
                Some(
                    h_flex()
                        .id(("atlas-neighbor", rank))
                        .test_support()
                        .role(Role::Button)
                        .aria_label(name.clone())
                        .w_full()
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .items_center()
                        .gap_2()
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover_bg))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.select_node(Some(nb_idx), true, cx);
                        }))
                        .child(
                            Icon::new(file_icon(ext))
                                .size_3p5()
                                .flex_shrink_0()
                                .text_color(theme.muted_foreground),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_xs()
                                .text_color(theme.foreground)
                                .child(name),
                        )
                        .child(
                            div()
                                .font_family(theme.mono_font_family.clone())
                                .font_features(TABULAR_FIGURES.clone())
                                .text_size(px(10.))
                                .text_color(theme.muted_foreground)
                                .child(pct),
                        )
                        .into_any_element(),
                )
            })
            .collect();

        Some(
            v_flex()
                .pt_2()
                .border_t_1()
                .border_color(theme.border.opacity(0.6))
                .gap_1()
                .child(
                    div()
                        .text_size(px(10.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.muted_foreground)
                        .child("Nearest Neighbors"),
                )
                .children(rows)
                .into_any_element(),
        )
    }

    fn relative_label(&self, path: &Path) -> SharedString {
        if let Some(scope) = self.scope.as_deref()
            && let Ok(rel) = path.strip_prefix(scope)
        {
            return rel.display().to_string().into();
        }
        path.display().to_string().into()
    }
}

fn render_inspector_header(
    ext: &str,
    meta: SharedString,
    cx: &Context<AtlasView>,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    h_flex()
        .flex_shrink_0()
        .items_center()
        .justify_between()
        .gap_2()
        .px_3()
        .py_2()
        .border_b_1()
        .border_color(theme.border.opacity(0.6))
        .child(
            h_flex()
                .min_w_0()
                .items_center()
                .gap_1p5()
                .child(
                    Icon::new(file_icon(ext))
                        .size_3p5()
                        .flex_shrink_0()
                        .text_color(theme.muted_foreground),
                )
                .child(
                    div()
                        .font_family(theme.mono_font_family.clone())
                        .font_features(TABULAR_FIGURES.clone())
                        .text_size(px(10.))
                        .text_color(theme.muted_foreground)
                        .truncate()
                        .child(meta),
                ),
        )
        .child(
            Button::new("atlas-inspector-close")
                .ghost()
                .xsmall()
                .compact()
                .icon(Icons::Close)
                .tooltip("Close inspector (Esc)")
                .accessibility_label("Close inspector")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.select_node(None, false, cx);
                })),
        )
}

#[expect(
    clippy::too_many_arguments,
    reason = "stateless Hover Peek card builder takes pre-resolved node metadata"
)]
fn render_hover_peek_card(
    sample: PresenceSample,
    look: Option<Look>,
    ext: &str,
    name: SharedString,
    meta: SharedString,
    cluster_name: Option<SharedString>,
    playing: bool,
    cx: &App,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let preview = render_hover_peek_preview(look, cx);
    let lift_y = px(4.0 * (1.0 - sample.progress));

    v_flex()
        .id("atlas-hover-card")
        .test_support()
        .role(Role::Tooltip)
        .aria_label(name.clone())
        .relative()
        .top(lift_y)
        .w(px(HOVER_PEEK_WIDTH_PX))
        .popover_style(cx)
        .rounded(theme.radius_lg)
        .overflow_hidden()
        .when(sample.progress < 0.999, |el| {
            el.opacity(presence_opacity(sample))
                .shadow(scaled_popover_shadow(sample.progress.powi(3), cx))
        })
        .children(preview)
        .child(
            v_flex()
                .px_2p5()
                .py_2()
                .gap_1()
                .child(
                    h_flex()
                        .items_center()
                        .gap_1p5()
                        .child(
                            Icon::new(file_icon(ext))
                                .size_3p5()
                                .flex_shrink_0()
                                .text_color(theme.muted_foreground),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .child(name),
                        )
                        .when(playing, |row| {
                            row.child(
                                Icon::new(Icons::Volume2)
                                    .size_3p5()
                                    .flex_shrink_0()
                                    .text_color(theme.primary),
                            )
                        }),
                )
                .child(
                    h_flex()
                        .items_center()
                        .gap_1p5()
                        .child(
                            div()
                                .font_family(theme.mono_font_family.clone())
                                .font_features(TABULAR_FIGURES.clone())
                                .text_size(px(10.))
                                .text_color(theme.muted_foreground)
                                .child(meta),
                        )
                        .when_some(cluster_name, |row, label| {
                            row.child(
                                div()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_full_style(cx)
                                    .bg(theme.secondary)
                                    .text_size(px(10.))
                                    .text_color(theme.secondary_foreground)
                                    .truncate()
                                    .child(label),
                            )
                        }),
                ),
        )
}

fn render_inspector_meta(
    name: SharedString,
    rel: SharedString,
    cluster_name: Option<SharedString>,
    cx: &App,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    v_flex()
        .gap_1()
        .child(
            div()
                .id("atlas-inspector-name")
                .test_support()
                .role(Role::Label)
                .aria_label(name.clone())
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .truncate()
                .text_color(theme.foreground)
                .child(name),
        )
        .child(
            div()
                .text_size(px(10.))
                .truncate()
                .text_color(theme.muted_foreground)
                .child(rel),
        )
        .when_some(cluster_name, |col, cluster_label| {
            col.child(
                h_flex().child(
                    div()
                        .px_1p5()
                        .py_0p5()
                        .rounded_full_style(cx)
                        .bg(theme.secondary)
                        .text_size(px(10.))
                        .text_color(theme.secondary_foreground)
                        .truncate()
                        .child(cluster_label),
                ),
            )
        })
}

fn render_inspector_actions(
    idx: usize,
    is_audio: bool,
    playing: bool,
    bridge_anchor: Option<usize>,
    audio_path: Arc<Path>,
    reveal_path: std::path::PathBuf,
    cx: &Context<AtlasView>,
) -> impl IntoElement + use<> {
    let bridge_label = match bridge_anchor {
        None => "Path",
        Some(start) if start == idx => "Start Set",
        Some(_) => "Path Here",
    };
    let bridge_active = bridge_anchor.is_some();
    h_flex()
        .flex_wrap()
        .gap_1p5()
        .child(
            Button::new("atlas-inspector-open")
                .xsmall()
                .primary()
                .label("Open")
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.open_node(idx, cx);
                })),
        )
        .when(is_audio, |row| {
            row.child(
                Button::new("atlas-inspector-play")
                    .xsmall()
                    .outline()
                    .icon(if playing { Icons::Square } else { Icons::Play })
                    .label(if playing { "Stop" } else { "Play" })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_audition_path(Arc::clone(&audio_path), cx);
                    })),
            )
        })
        .child(
            Button::new("atlas-inspector-similar")
                .xsmall()
                .outline()
                .icon(Icons::Sparkles)
                .label("Find Similar")
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.find_similar_node(idx, cx);
                })),
        )
        .child({
            let btn = Button::new("atlas-inspector-bridge")
                .xsmall()
                .icon(Icons::Route)
                .label(bridge_label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.trigger_bridge_node(idx, cx);
                }));
            if bridge_active {
                btn.primary()
            } else {
                btn.outline()
            }
        })
        .child(
            Button::new("atlas-inspector-reveal")
                .xsmall()
                .ghost()
                .label(REVEAL_SHORT)
                .tooltip(REVEAL)
                .accessibility_label(REVEAL)
                .on_click(move |_, _, cx| cx.reveal_path(&reveal_path)),
        )
}

fn render_compass_pole_pins(idx: usize, cx: &Context<AtlasView>) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let mut row = h_flex().items_center().gap_1();
    for pole in CompassPole::ALL {
        row = row.child(
            Button::new(pole.pin_id())
                .xsmall()
                .outline()
                .compact()
                .label(pole.short_label())
                .tooltip(format!("Set as Compass {} pole", pole.short_label()))
                .accessibility_label(format!("Set as Compass {} pole", pole.short_label()))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.pin_node_as_compass_pole(idx, pole, window, cx);
                })),
        );
    }
    v_flex()
        .pt_2()
        .border_t_1()
        .border_color(theme.border.opacity(0.6))
        .gap_1()
        .child(
            div()
                .text_size(px(10.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.muted_foreground)
                .child("Compass Pole"),
        )
        .child(row)
}

fn render_preview(look: Option<Look>, ext: &str, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let inner = match look {
        Some(Look::Picture(image) | Look::Audio { image, .. }) => div()
            .size_full()
            .p_1p5()
            .flex()
            .items_center()
            .justify_center()
            .child(img(image).size_full().object_fit(ObjectFit::ScaleDown))
            .into_any_element(),
        Some(Look::Video { frames, .. }) if !frames.is_empty() => div()
            .size_full()
            .bg(crate::theme::video_backdrop())
            .flex()
            .items_center()
            .justify_center()
            .child(
                img(Arc::clone(&frames[0]))
                    .size_full()
                    .object_fit(ObjectFit::ScaleDown),
            )
            .into_any_element(),
        Some(Look::Text(head)) => div()
            .size_full()
            .p_2()
            .overflow_hidden()
            .font_family(theme.mono_font_family.clone())
            .text_size(px(9.))
            .text_color(theme.muted_foreground)
            .child(head)
            .into_any_element(),
        _ => div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .child(
                Icon::new(file_icon(ext))
                    .size_6()
                    .text_color(theme.muted_foreground),
            )
            .into_any_element(),
    };

    div()
        .w_full()
        .h(px(148.))
        .rounded_md()
        .overflow_hidden()
        .bg(theme.background)
        .border_1()
        .border_color(theme.border.opacity(0.6))
        .child(inner)
        .into_any_element()
}

fn render_hover_peek_preview(look: Option<Look>, cx: &App) -> Option<AnyElement> {
    let theme = cx.theme();
    match look {
        Some(Look::Picture(image) | Look::Audio { image, .. }) => Some(
            div()
                .w_full()
                .h(px(108.))
                .bg(theme.background)
                .border_b_1()
                .border_color(theme.border.opacity(0.6))
                .p_1p5()
                .flex()
                .items_center()
                .justify_center()
                .child(img(image).size_full().object_fit(ObjectFit::ScaleDown))
                .into_any_element(),
        ),
        Some(Look::Video { frames, .. }) if !frames.is_empty() => Some(
            div()
                .w_full()
                .h(px(108.))
                .bg(crate::theme::video_backdrop())
                .border_b_1()
                .border_color(theme.border.opacity(0.6))
                .flex()
                .items_center()
                .justify_center()
                .child(
                    img(Arc::clone(&frames[0]))
                        .size_full()
                        .object_fit(ObjectFit::ScaleDown),
                )
                .into_any_element(),
        ),
        Some(Look::Text(head)) => Some(
            div()
                .w_full()
                .h(px(58.))
                .p_2()
                .overflow_hidden()
                .bg(theme.background)
                .border_b_1()
                .border_color(theme.border.opacity(0.6))
                .font_family(theme.mono_font_family.clone())
                .text_size(px(9.))
                .text_color(theme.muted_foreground)
                .child(head)
                .into_any_element(),
        ),
        _ => None,
    }
}

const fn kind_label(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Image => "Image",
        MediaKind::Audio => "Audio",
        MediaKind::Video => "Video",
        MediaKind::Text => "Text",
    }
}

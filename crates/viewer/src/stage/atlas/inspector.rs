//! Live side inspector for the hovered or selected Semantic Atlas node (`STR-71`).

use std::path::Path;
use std::sync::Arc;

use explorer::format_storage_size;
use gpui_kit::assets::IconName as Icons;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, Context, FontWeight, IntoElement, ObjectFit, ParentElement as _, Role,
    SharedString, StatefulInteractiveElement as _, Styled as _, StyledImage as _,
    TestSupportExt as _, div, img, prelude::*, px,
};

use super::compass::CompassPole;
use super::{AtlasView, file_name};
use crate::menus::REVEAL;
use crate::row::file_icon;
use crate::search::MediaKind;
use crate::stage::gallery::thumbs::Look;
use crate::theme::TABULAR_FIGURES;

impl AtlasView {
    pub(super) fn render_inspector(&mut self, idx: usize, cx: &Context<Self>) -> AnyElement {
        let Some(node) = self.layout.nodes.get(idx).cloned() else {
            return div().into_any_element();
        };
        let theme = cx.theme();
        let name: SharedString = file_name(&node.path).into();
        let rel = self.relative_label(&node.path);
        let ext = node
            .path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_owned();
        let meta: SharedString = format!(
            "{} · {}",
            kind_label(node.kind),
            format_storage_size(node.size),
        )
        .into();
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

        let actions = render_inspector_actions(idx, is_audio, playing, audio_path, reveal_path, cx);
        let compass_pins = render_compass_pole_pins(idx, cx);
        let neighbors = self.render_neighbors_list(idx, cx);

        div()
            .id("atlas-inspector")
            .test_support()
            .role(Role::Region)
            .aria_label(name.clone())
            .w(px(268.))
            .flex_shrink_0()
            .h_full()
            .border_l_1()
            .border_color(theme.border.opacity(0.6))
            .bg(theme
                .sidebar
                .opacity(if theme.is_dark() { 0.35 } else { 0.5 }))
            .child(
                v_flex()
                    .size_full()
                    .overflow_y_scrollbar()
                    .p_3()
                    .gap_3()
                    .child(render_preview(look, &ext, cx))
                    .child(render_inspector_meta(name, rel, meta, cluster_name, cx))
                    .child(actions)
                    .child(compass_pins)
                    .children(neighbors),
            )
            .into_any_element()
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
                    reason = "cosine score clamped to 0..=1 maps cleanly to percentage"
                )]
                let pct: SharedString =
                    format!("{}%", (score.clamp(0.0, 1.0) * 100.0).round() as u8).into();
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
                        .child("NEAREST NEIGHBORS"),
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

fn render_inspector_meta(
    name: SharedString,
    rel: SharedString,
    meta: SharedString,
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
                .when_some(cluster_name, |row, cluster_label| {
                    row.child(
                        div()
                            .px_1p5()
                            .py_0p5()
                            .rounded_full()
                            .bg(theme.secondary)
                            .text_size(px(10.))
                            .text_color(theme.secondary_foreground)
                            .truncate()
                            .child(cluster_label),
                    )
                }),
        )
}

fn render_inspector_actions(
    idx: usize,
    is_audio: bool,
    playing: bool,
    audio_path: Arc<Path>,
    reveal_path: std::path::PathBuf,
    cx: &Context<AtlasView>,
) -> impl IntoElement + use<> {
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
                .label("Similar")
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.find_similar_node(idx, cx);
                })),
        )
        .child(
            Button::new("atlas-inspector-reveal")
                .xsmall()
                .ghost()
                .label("Reveal")
                .tooltip(REVEAL)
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
                .child("COMPASS POLE"),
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
            .bg(gpui_kit::black().opacity(0.85))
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

const fn kind_label(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Image => "Image",
        MediaKind::Audio => "Audio",
        MediaKind::Video => "Video",
        MediaKind::Text => "Text",
    }
}

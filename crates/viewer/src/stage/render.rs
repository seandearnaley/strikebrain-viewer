//! Drawing the stage: the file in its viewer, a file it cannot show, and
//! the position in the gallery.

use std::path::Path;

use explorer::format_size;
use gpui_kit::assets::IconName as AssetIcon;
use gpui_kit::component::button::{Button, ButtonGroup, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Icon, Selectable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, Context, Entity, Hsla, IntoElement, ParentElement as _, Render, Role,
    SharedString, StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, Window, div,
    prelude::*, px,
};

use crate::audio::format_duration_ms;
use crate::explorer_panel::grouped;
use crate::keys::{
    ATLAS, FocusFirstTile, FocusLastTile, FocusNextTile, FocusPreviousTile, FocusTileAbove,
    FocusTileBelow, FocusTilePageDown, FocusTilePageUp, GALLERY, OpenTile, PRESENTATION,
    QUICK_STAGE, STAGE, STORAGE, ScrollDown, ScrollPageDown, ScrollPageUp, ScrollToBottom,
    ScrollToTop, ScrollUp, ShowGallery, StorageFocusFirst, StorageFocusLast, StorageFocusNext,
    StorageFocusPageDown, StorageFocusPageUp, StorageFocusPrevious, StorageOpenFocused,
    StorageParentFolder, ToggleCheck, ToggleTable,
};
use crate::search::SemanticHeatmap;
use crate::state::{Motion, TileMotion};
use crate::theme::TABULAR_FIGURES;

use super::mermaid::MermaidFileView;
use super::text::Scroll;
use super::zoom::zoom_buttons;
use super::{Content, Gallery, Stage};

pub(super) fn render_semantic_heatmap_strip<V: 'static>(
    group_id: &'static str,
    span_prefix: &'static str,
    heatmap: &SemanticHeatmap,
    pad_x: f32,
    accent: Hsla,
    cx: &Context<V>,
    on_seek: fn(&mut V, u64, &mut Context<V>),
) -> impl IntoElement + use<V> {
    let theme = cx.theme();
    let aria: SharedString = format!("{} semantic segments", heatmap.spans.len()).into();
    div()
        .id(group_id)
        .test_support()
        .role(Role::Group)
        .aria_label(aria)
        .w_full()
        .h(px(12.))
        .px(px(pad_x))
        .rounded_sm()
        .bg(theme
            .secondary
            .opacity(if theme.is_dark() { 0.35 } else { 0.45 }))
        .overflow_hidden()
        .child(
            div()
                .relative()
                .size_full()
                .children(heatmap.spans.iter().enumerate().map(|(ix, span)| {
                    let width_frac = (span.end_frac - span.start_frac).max(0.02);
                    let is_peak = ix == heatmap.peak_index;
                    let bar_h = if is_peak {
                        1.0_f32
                    } else {
                        (0.22 + 0.78 * span.intensity).clamp(0.22, 1.0)
                    };
                    let opacity = (0.14 + 0.82 * span.intensity).clamp(0.14, 0.96);
                    let start_ms = span.start_ms.unwrap_or(0);
                    #[expect(
                        clippy::cast_possible_truncation,
                        clippy::cast_sign_loss,
                        reason = "cosine score clamped to 0..=1 maps to percentage"
                    )]
                    let pct = (span.score.clamp(0.0, 1.0) * 100.0).round() as u8;
                    let tip: SharedString =
                        format!("{} · {pct}%", format_duration_ms(start_ms, false)).into();
                    div()
                        .id((span_prefix, ix))
                        .test_support()
                        .role(Role::Button)
                        .aria_label(tip.clone())
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left(gpui_kit::relative(span.start_frac))
                        .w(gpui_kit::relative(width_frac))
                        .flex()
                        .items_end()
                        .cursor_pointer()
                        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            on_seek(this, start_ms, cx);
                        }))
                        .child(
                            div()
                                .w_full()
                                .h(gpui_kit::relative(bar_h))
                                .rounded_t(px(1.5))
                                .bg(accent.opacity(opacity)),
                        )
                })),
        )
}

pub(super) fn select_file(
    stage: &Entity<Stage>,
    selected: bool,
    window: &Window,
) -> impl IntoElement + use<> {
    Checkbox::new("stage-check")
        .small()
        .checked(selected)
        .tab_stop(false)
        .tooltip("Select (X)")
        .accessibility_label("Select File")
        .on_change(window.listener_for(stage, |this, _, _, cx| this.toggle_check(cx)))
}

pub(super) fn following_button(cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    Button::new("stage-follow-active")
        .icon(Icon::new(AssetIcon::Radio).text_color(theme.primary))
        .label("Following")
        .ghost()
        .compact()
        .small()
        .selected(true)
        .tooltip("Stop Following Folder")
        .accessibility_label("Following Folder")
        .on_click(|_, window, cx| {
            window.dispatch_action(Box::new(crate::keys::ToggleFollowFolder), cx);
        })
}

impl Stage {
    fn render_content(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        Some(match &self.content {
            Content::Blank => return super::empty::render_empty_stage(self.asked.empty),
            Content::Image(file, len) => self.render_image(file, *len, window, cx),
            Content::Audio(_) => self.audio.clone().into_any_element(),
            Content::Video(_) => self.video.clone().into_any_element(),
            Content::Markdown(file) => {
                let inner = self
                    .text_views
                    .render_markdown(file.name.clone(), cx.weak_entity());
                self.wrap_with_text_heatmap(inner, cx)
            }
            Content::Code(file) => {
                let inner = self.text_views.render_code(file.name.clone(), cx);
                self.wrap_with_text_heatmap(inner, cx)
            }
            Content::Table(file) => {
                let inner = self.table.render(file.name.clone(), self.find.is_open());
                self.wrap_with_text_heatmap(inner, cx)
            }
            Content::Mermaid(_) => self.mermaid_file.clone().into_any_element(),
            Content::Pdf(_) => self.pdf.clone().into_any_element(),
            Content::Unsupported { name, size, why } => {
                unsupported(name.clone(), *size, *why, cx.theme().muted_foreground)
            }
        })
    }

    /// Whether the presentation shows a picture.
    fn presents_image(&self) -> bool {
        self.asked.presenting && matches!(self.content, Content::Image(..) | Content::Pdf(_))
    }

    /// The bar under the file: its place in the gallery, quiet and
    /// centred, and left of it the grid button back to the gallery while
    /// two or more files are checked.
    fn render_bar(&self, window: &Window, cx: &Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let position = self.asked.position.map(|(at, of)| {
            let text: SharedString = format!("{at} / {of}").into();
            div()
                .id("stage-position")
                .test_support()
                .role(Role::Label)
                .aria_label(text.clone())
                .flex_shrink_0()
                .whitespace_nowrap()
                .font_family(theme.mono_font_family.clone())
                .font_features(TABULAR_FIGURES.clone())
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(text)
        });
        let back = self.asked.back.map(|destination| {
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
                .on_click(cx.listener(|this, _, window, cx| this.show_gallery(false, window, cx)))
        });
        // Either side of the position takes half of what is left, so the
        // position stays centred with the button against it.
        h_flex()
            .flex_shrink_0()
            .h_8()
            .w_full()
            .gap_2()
            .child(h_flex().flex_1().min_w_0().justify_end().children(back))
            .children(position)
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_1()
                    .children(
                        self.asked
                            .check
                            .map(|selected| select_file(&cx.entity(), selected, window)),
                    )
                    .when(self.asked.following && !self.asked.presenting, |row| {
                        row.child(following_button(cx))
                    })
                    .children(self.render_table_switch(cx))
                    .children(self.render_mermaid_switch(cx))
                    .children(self.render_pdf_controls(window, cx)),
            )
    }

    fn render_pdf_controls(
        &self,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let status = self
            .pdf_status
            .filter(|_| matches!(self.content, Content::Pdf(_)))?;
        let page: SharedString =
            format!("Page {} of {}", grouped(status.page), grouped(status.pages)).into();
        let set = |stage: &mut Self, scale, cx: &mut Context<Self>| {
            stage.pdf.update(cx, |pdf, cx| pdf.set_scale(scale, cx));
        };
        let zoom = (status.scale, status.fitted);
        Some(
            h_flex()
                .ml_auto()
                .flex_shrink_0()
                .pr_2()
                .gap_3()
                .items_center()
                .child(
                    div()
                        .id("stage-pdf-page")
                        .test_support()
                        .role(Role::Label)
                        .aria_label(page.clone())
                        .whitespace_nowrap()
                        .font_features(TABULAR_FIGURES.clone())
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(page),
                )
                .child(h_flex().gap_1().children(zoom_buttons(
                    &cx.entity(),
                    zoom,
                    "Fit width",
                    window,
                    set,
                ))),
        )
    }

    fn render_table_switch(&self, cx: &Context<Self>) -> Option<impl IntoElement + use<>> {
        let as_table = self.shows_table()?;
        let size = as_table.then(|| {
            let size = self.table.size_label(cx);
            div()
                .id("stage-table-size")
                .test_support()
                .role(Role::Label)
                .aria_label(size.clone())
                .whitespace_nowrap()
                .font_features(TABULAR_FIGURES.clone())
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(size)
        });
        let button = |id, label: &'static str, selected| {
            let stage = self.focus_handle.clone();
            Button::new(id)
                .label(label)
                .tooltip(format!("{label} (T)"))
                .accessibility_label(label)
                .selected(selected)
                .when(!selected, |button| {
                    button.on_click(move |_, window, cx| {
                        stage.dispatch_action(&ToggleTable, window, cx);
                    })
                })
        };
        Some(
            h_flex()
                .ml_auto()
                .flex_shrink_0()
                .pr_2()
                .gap_3()
                .items_center()
                .children(size)
                .child(
                    ButtonGroup::new("stage-table-switch")
                        .xsmall()
                        .compact()
                        .child(button("stage-as-table", "Table", as_table))
                        .child(button("stage-as-text", "Text", !as_table)),
                ),
        )
    }

    fn render_mermaid_zoom(&self, cx: &Context<Self>) -> Option<impl IntoElement + use<>> {
        let (scale, is_fitted, is_actual) = self.mermaid_file.read(cx).zoom_status()?;
        Some(
            h_flex()
                .id("stage-mermaid-hud")
                .test_support()
                .items_center()
                .gap_0p5()
                .child(
                    Button::new("stage-mermaid-zoom-out")
                        .label("−")
                        .small()
                        .compact()
                        .ghost()
                        .tooltip("Zoom out")
                        .accessibility_label("Zoom out")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.mermaid_file.update(cx, MermaidFileView::zoom_out);
                        })),
                )
                .child(
                    Button::new("stage-mermaid-zoom-actual")
                        .label(format!("{:.0}%", scale * 100.0))
                        .font_features(TABULAR_FIGURES.clone())
                        .small()
                        .compact()
                        .ghost()
                        .selected(is_actual)
                        .tooltip("Actual size (100%)")
                        .accessibility_label("Actual size (100%)")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.mermaid_file.update(cx, MermaidFileView::zoom_actual);
                        })),
                )
                .child(
                    Button::new("stage-mermaid-zoom-in")
                        .label("+")
                        .small()
                        .compact()
                        .ghost()
                        .tooltip("Zoom in")
                        .accessibility_label("Zoom in")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.mermaid_file.update(cx, MermaidFileView::zoom_in);
                        })),
                )
                .child(
                    Button::new("stage-mermaid-zoom-fit")
                        .label("Fit")
                        .small()
                        .compact()
                        .ghost()
                        .selected(is_fitted)
                        .tooltip("Fit to window")
                        .accessibility_label("Fit to window")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.mermaid_file.update(cx, MermaidFileView::zoom_reset);
                        })),
                ),
        )
    }

    fn render_mermaid_switch(&self, cx: &Context<Self>) -> Option<impl IntoElement + use<>> {
        let as_diagram = self.shows_mermaid()?;
        let family = as_diagram
            .then(|| self.mermaid_file.read(cx).family_label())
            .flatten()
            .map(|label| {
                div()
                    .id("stage-mermaid-family")
                    .test_support()
                    .role(Role::Label)
                    .aria_label(label.clone())
                    .whitespace_nowrap()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(label)
            });
        let zoom = (as_diagram && !self.asked.presenting)
            .then(|| self.render_mermaid_zoom(cx))
            .flatten();
        let button = |id, label: &'static str, selected| {
            let stage = self.focus_handle.clone();
            Button::new(id)
                .label(label)
                .tooltip(format!("{label} (T)"))
                .accessibility_label(label)
                .selected(selected)
                .when(!selected, |button| {
                    button.on_click(move |_, window, cx| {
                        stage.dispatch_action(&ToggleTable, window, cx);
                    })
                })
        };
        Some(
            h_flex()
                .ml_auto()
                .flex_shrink_0()
                .pr_2()
                .gap_3()
                .items_center()
                .children(family)
                .children(zoom)
                .child(
                    ButtonGroup::new("stage-mermaid-switch")
                        .xsmall()
                        .compact()
                        .child(button("stage-as-mermaid", "Diagram", as_diagram))
                        .child(button("stage-as-mermaid-source", "Source", !as_diagram)),
                ),
        )
    }

    fn render_presented_check(
        &self,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let selected = self.asked.check.filter(|_| self.presents_check)?;
        let theme = cx.theme();
        Some(
            h_flex()
                .absolute()
                .bottom_4()
                .left_0()
                .right_0()
                .justify_center()
                .child(
                    div()
                        .p_2()
                        .rounded_full()
                        .bg(theme.popover)
                        .border_1()
                        .border_color(theme.border)
                        .child(select_file(&cx.entity(), selected, window)),
                ),
        )
    }

    /// Hands a key the gallery acts on to it.
    fn gallery_key(&mut self, motion: TileMotion, cx: &mut Context<Self>) {
        self.gallery
            .update(cx, |gallery, cx| gallery.move_focus(motion, cx));
    }

    fn wrap_with_text_heatmap(&self, inner: impl IntoElement, cx: &Context<Self>) -> AnyElement {
        let Some(heatmap) = self.heatmap.as_ref() else {
            return inner.into_any_element();
        };
        let theme = cx.theme();
        let accent = theme.warning;
        let aria: SharedString = format!("{} semantic passages", heatmap.spans.len()).into();
        let strip = div()
            .id("text-semantic-heatmap")
            .test_support()
            .role(Role::Group)
            .aria_label(aria)
            .absolute()
            .top_2()
            .bottom_2()
            .right_3()
            .w(px(10.))
            .rounded_full()
            .bg(theme
                .secondary
                .opacity(if theme.is_dark() { 0.35 } else { 0.45 }))
            .overflow_hidden()
            .children(heatmap.spans.iter().enumerate().map(|(ix, span)| {
                let height_frac = (span.end_frac - span.start_frac).max(0.025);
                let opacity = (0.14 + 0.82 * span.intensity).clamp(0.14, 0.96);
                let byte_offset = span.byte_offset;
                let start_frac = span.start_frac;
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "cosine score clamped to 0..=1 maps to percentage"
                )]
                let pct = (span.score.clamp(0.0, 1.0) * 100.0).round() as u8;
                let tip: SharedString = format!("Passage {} · {pct}%", ix + 1).into();
                div()
                    .id(("text-heatmap-span", ix))
                    .test_support()
                    .role(Role::Button)
                    .aria_label(tip.clone())
                    .absolute()
                    .left_0()
                    .right_0()
                    .top(gpui_kit::relative(span.start_frac))
                    .h(gpui_kit::relative(height_frac))
                    .rounded_sm()
                    .bg(accent.opacity(opacity))
                    .cursor_pointer()
                    .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.jump_to_text_span(byte_offset, start_frac, cx);
                    }))
            }));
        div()
            .relative()
            .size_full()
            .child(inner)
            .child(strip)
            .into_any_element()
    }

    fn jump_to_text_span(
        &mut self,
        byte_offset: Option<usize>,
        start_frac: f32,
        cx: &mut Context<Self>,
    ) {
        match &self.content {
            Content::Code(_) => {
                if let Some(offset) = byte_offset {
                    self.text_views.jump_to_code_byte(offset, cx);
                }
            }
            Content::Table(_) => {
                if let Some(offset) = byte_offset {
                    self.table.jump_to_byte(offset, cx);
                }
            }
            Content::Markdown(_) => {
                self.text_views.scroll_markdown_fraction(start_frac, cx);
            }
            _ => {}
        }
        cx.notify();
    }
}

/// A number for a path, to key an element by its file.
pub(super) fn path_key(path: &Path) -> usize {
    use std::hash::{Hash as _, Hasher as _};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    path.hash(&mut hasher);
    // Only a key: on a 32-bit target, half the bits do as well.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "a key, not a count: losing high bits only makes collisions likelier"
    )]
    let key = hasher.finish() as usize;
    key
}

/// A file the stage cannot show: its name and size, centred and muted.
pub(super) fn unsupported(
    name: SharedString,
    size: Option<u64>,
    why: Option<&'static str>,
    muted: Hsla,
) -> AnyElement {
    let size: Option<SharedString> = size.map(|bytes| format_size(bytes).into());
    let locked = why == Some("Password-protected");
    v_flex()
        .id("stage-unsupported")
        .test_support()
        .role(Role::Group)
        .aria_label(name.clone())
        .size_full()
        .items_center()
        .justify_center()
        .gap_1()
        .px_8()
        .text_color(muted)
        .when(locked, |view| {
            view.child(Icon::new(AssetIcon::Lock).size_6().mb_1().text_color(muted))
        })
        .child(
            div()
                .id("stage-file")
                .test_support()
                .role(Role::Label)
                .aria_label(name.clone())
                .max_w_full()
                .truncate()
                .text_sm()
                .child(name),
        )
        .when_some(size, |view, size| {
            view.child(
                div()
                    .id("stage-size")
                    .test_support()
                    .role(Role::Label)
                    .aria_label(size.clone())
                    .text_xs()
                    .font_features(TABULAR_FIGURES.clone())
                    .child(size),
            )
        })
        .when_some(why, |view, why| {
            view.child(
                div()
                    .id("stage-why")
                    .test_support()
                    .role(Role::Label)
                    .aria_label(why)
                    .text_xs()
                    .child(why),
            )
        })
        .into_any_element()
}

impl Stage {
    fn render_stage_layout(
        &self,
        stage: impl IntoElement,
        find_bar: Option<AnyElement>,
        presented_check: Option<impl IntoElement>,
        show_inspector: bool,
        show_related: bool,
    ) -> gpui_kit::Div {
        let viewport = div()
            .relative()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .size_full()
            .child(stage)
            .children(find_bar)
            .children(presented_check)
            .when(show_inspector, |el| el.child(self.inspector.clone()));
        h_flex()
            .size_full()
            .child(viewport)
            .when(show_related, |row| row.child(self.related.clone()))
    }

    fn bind_stage_actions<E: InteractiveElement>(el: E, cx: &Context<Self>) -> E {
        el.on_action(cx.listener(Self::copy_image_text))
            .on_action(cx.listener(Self::select_all_image_text))
            .on_action(
                cx.listener(|this, _: &crate::keys::DismissQuickView, _, cx| {
                    if this.quick_view && this.zoom.clear_text_selection() {
                        cx.notify();
                    } else {
                        cx.propagate();
                    }
                }),
            )
            .on_action(cx.listener(Self::next_file))
            .on_action(cx.listener(Self::previous_file))
            .on_action(cx.listener(Self::present))
            .on_action(cx.listener(Self::leave_presentation))
            .on_action(cx.listener(|this, _: &ToggleCheck, _, cx| this.toggle_check(cx)))
            .on_action(cx.listener(Self::toggle_table))
            .on_action(cx.listener(Self::atlas_dismiss))
            .on_action(cx.listener(Self::toggle_audio_loop))
            .on_action(cx.listener(Self::toggle_audio_mute))
            .on_action(cx.listener(|this, _: &ScrollUp, _, cx| this.scroll(Scroll::Up, cx)))
            .on_action(cx.listener(|this, _: &ScrollDown, _, cx| this.scroll(Scroll::Down, cx)))
            .on_action(cx.listener(|this, _: &ScrollPageUp, _, cx| {
                this.scroll(Scroll::PageUp, cx);
            }))
            .on_action(cx.listener(|this, _: &ScrollPageDown, _, cx| {
                this.scroll(Scroll::PageDown, cx);
            }))
            .on_action(cx.listener(|this, _: &ScrollToTop, _, cx| this.scroll(Scroll::Top, cx)))
            .on_action(cx.listener(|this, _: &ScrollToBottom, _, cx| {
                this.scroll(Scroll::Bottom, cx);
            }))
            .on_action(cx.listener(|this, _: &ShowGallery, window, cx| {
                this.show_gallery(true, window, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusPreviousTile, _, cx| {
                this.gallery_key(TileMotion::Previous, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusNextTile, _, cx| {
                this.gallery_key(TileMotion::Next, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusTileAbove, _, cx| {
                this.gallery_key(TileMotion::Up, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusTileBelow, _, cx| {
                this.gallery_key(TileMotion::Down, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusFirstTile, _, cx| {
                this.gallery_key(TileMotion::First, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusLastTile, _, cx| {
                this.gallery_key(TileMotion::Last, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusTilePageUp, _, cx| {
                this.gallery_key(TileMotion::PageUp(1), cx);
            }))
            .on_action(cx.listener(|this, _: &FocusTilePageDown, _, cx| {
                this.gallery_key(TileMotion::PageDown(1), cx);
            }))
            .on_action(cx.listener(|this, _: &OpenTile, _, cx| {
                this.gallery.update(cx, Gallery::open_focused);
            }))
            .on_action(cx.listener(|this, _: &StorageFocusPrevious, _, cx| {
                this.storage
                    .update(cx, |s, cx| s.move_focus(Motion::Up(1), cx));
            }))
            .on_action(cx.listener(|this, _: &StorageFocusNext, _, cx| {
                this.storage
                    .update(cx, |s, cx| s.move_focus(Motion::Down(1), cx));
            }))
            .on_action(cx.listener(|this, _: &StorageFocusFirst, _, cx| {
                this.storage
                    .update(cx, |s, cx| s.move_focus(Motion::First, cx));
            }))
            .on_action(cx.listener(|this, _: &StorageFocusLast, _, cx| {
                this.storage
                    .update(cx, |s, cx| s.move_focus(Motion::Last, cx));
            }))
            .on_action(cx.listener(|this, _: &StorageFocusPageUp, _, cx| {
                this.storage
                    .update(cx, |s, cx| s.move_focus(Motion::Up(10), cx));
            }))
            .on_action(cx.listener(|this, _: &StorageFocusPageDown, _, cx| {
                this.storage
                    .update(cx, |s, cx| s.move_focus(Motion::Down(10), cx));
            }))
            .on_action(cx.listener(|this, _: &StorageOpenFocused, _, cx| {
                this.storage.update(cx, super::StorageView::open_focused);
            }))
            .on_action(cx.listener(|this, _: &StorageParentFolder, _, cx| {
                this.storage.update(cx, super::StorageView::go_parent);
            }))
    }
}

impl Render for Stage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.renders += 1;
        if self.asked.is_search() {
            let theme = cx.theme();
            return div().relative().size_full().child(
                v_flex()
                    .id("stage")
                    .test_support()
                    .size_full()
                    .bg(theme.background)
                    .text_color(theme.foreground)
                    .child(self.search.clone()),
            );
        }
        let compare = self.asked.is_compare();
        let storage = !compare
            && self.asked.folder.is_some()
            && self.asked.folder_layout == crate::FolderLayout::Storage;
        let atlas = !compare
            && self.asked.folder.is_some()
            && self.asked.folder_layout == crate::FolderLayout::Atlas;
        let gallery = !compare
            && (self.asked.is_gallery() || (self.asked.folder.is_some() && !storage && !atlas));
        let content = if compare {
            Some(self.compare.clone().into_any_element())
        } else if storage {
            Some(self.storage.clone().into_any_element())
        } else if atlas {
            Some(self.atlas.clone().into_any_element())
        } else if gallery {
            Some(self.gallery.clone().into_any_element())
        } else {
            self.render_content(window, cx)
        };
        let bar = (!compare && !self.has_image_hud(cx) && self.has_bar())
            .then(|| self.render_bar(window, cx));
        let presented_check = self.render_presented_check(window, cx);
        let theme = cx.theme();

        let find_bar = (self.find.is_open() && self.can_find_in_file())
            .then(|| self.render_find_bar(cx).into_any_element());
        let show_related = self.asked.related.is_open()
            && !self.asked.presenting
            && !compare
            && !storage
            && !atlas
            && !gallery
            && !matches!(self.content, Content::Blank);
        let show_inspector = self.asked.inspector.is_open()
            && !self.asked.presenting
            && (compare
                || (!storage && !atlas && !gallery && !matches!(self.content, Content::Blank)));
        let stage = Self::bind_stage_actions(
            v_flex()
                .id("stage")
                .test_support()
                .track_focus(&self.focus_handle)
                .key_context(if self.quick_view {
                    QUICK_STAGE
                } else if self.asked.presenting {
                    PRESENTATION
                } else if storage {
                    STORAGE
                } else if atlas {
                    ATLAS
                } else if gallery {
                    GALLERY
                } else {
                    STAGE
                }),
            cx,
        )
        .size_full()
        // A presented picture sits on black in either mode, as in a
        // photo viewer; everything else on the stage's surface.
        .bg(if self.presents_image() {
            crate::theme::presentation_backdrop()
        } else {
            theme.background
        })
        .text_color(theme.foreground)
        .child(
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .overflow_hidden()
                .children(content),
        )
        .children(bar);
        self.render_stage_layout(
            stage,
            find_bar,
            presented_check,
            show_inspector,
            show_related,
        )
    }
}

//! Rendering for the full-width Stage Search view: control bar, non-blocking
//! model banner, and virtualized Grid and List result surfaces.

use std::cell::Cell;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use explorer::{Check, HeldNode, KindFilter, format_size};
use gpui_kit::assets::IconName as Icons;
use gpui_kit::base::{Checkbox, CheckboxIndicator, CheckboxState};
use gpui_kit::component::button::{Button, ButtonGroup, ButtonVariants as _};
use gpui_kit::component::empty::{
    Empty, EmptyContent, EmptyHeader, EmptyMedia, EmptyMediaVariant, EmptyTitle,
};
use gpui_kit::component::input::Input;
use gpui_kit::component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::skeleton::Skeleton;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Selectable as _, Sizable as _, h_flex, v_flex, v_virtual_list,
};
use gpui_kit::{
    Anchor, AnyElement, App, Bounds, ClickEvent, Context, FontWeight, IntoElement, KeyDownEvent,
    MouseButton, MouseMoveEvent, ObjectFit, ParentElement as _, Pixels, Render, RenderImage, Role,
    SharedString, StatefulInteractiveElement, Styled as _, StyledImage as _, TestSupportExt as _,
    Window, canvas, container_query, div, img, prelude::*, px, uniform_list,
};

use super::{
    ActiveDownload, BannerState, ResultVectors, SearchLayout, StageSearch, StageSearchEvent,
};
use crate::explorer_panel::{ModelDownloadState, grouped};
use crate::keys::{SEARCH_INPUT, SEARCH_RESULTS};
use crate::row::file_icon;
use crate::search::{
    self, Hit, MediaKind, ModifiedFilter, Order, ResultLimit, SearchMode, SearchScope,
    SeedPolarity, SeedTarget, SeedTerm, Sensitivity, SizeFilter,
};
use crate::stage::gallery::grid::{GAP, Grid};
use crate::stage::gallery::thumbs::Look;
use crate::stage::grouping::{
    GroupLayout, GroupRow, ResultGrouping, RowMetrics, SlotRole, topic_header,
};
use crate::stage::related::relative_parent;
use crate::theme::TABULAR_FIGURES;

const KINDS: [(KindFilter, &str); 5] = [
    (KindFilter::All, "All"),
    (KindFilter::Images, "Images"),
    (KindFilter::Audio, "Audio"),
    (KindFilter::Video, "Video"),
    (KindFilter::Text, "Text"),
];

const CARD_MIN_WIDTH: Pixels = px(188.);
const CARD_EXTRA_CAPTION: Pixels = px(18.);
const LIST_ROW_HEIGHT: Pixels = px(64.);
const CARD_INSET: Pixels = px(8.);
const TEXT_SIZE: Pixels = px(9.);
const TEXT_LINE: Pixels = px(12.);

impl Render for StageSearch {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let show_banner = self.should_show_model_banner();
        v_flex()
            .id("stage-search")
            .test_support()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .capture_any_mouse_down(cx.listener(|this, _, _, cx| {
                if this.ring {
                    this.ring = false;
                    cx.notify();
                }
            }))
            .capture_key_down(cx.listener(Self::root_key_down))
            .child(self.render_controls(cx))
            .when(show_banner, |view| view.child(self.render_model_banner(cx)))
            .child(self.render_body(cx))
    }
}

impl StageSearch {
    fn should_show_model_banner(&self) -> bool {
        if self.banner.download.is_some() {
            return true;
        }
        if self.store.is_none() {
            return false;
        }
        if self.options.mode == SearchMode::Exact && self.seeds.is_empty() {
            return false;
        }
        if self.banner.core == BannerState::Missing {
            return true;
        }
        let media_seed = self
            .seeds
            .iter()
            .any(|term| term.target.requires_media_encoder());
        let media_kind = matches!(
            self.kind,
            KindFilter::Images | KindFilter::Audio | KindFilter::Video
        );
        self.banner.core == BannerState::Installed
            && self.settings.media_enabled
            && self.banner.media == BannerState::Missing
            && (media_kind || media_seed)
    }

    fn render_active_chips(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let mut chips: Vec<AnyElement> = Vec::new();
        if let Some(concept) = self.active_concept(cx) {
            chips.push(Self::render_concept_chip(&concept, cx));
        } else {
            let single_positive = self.seeds.len() == 1
                && self.seeds[0].polarity == SeedPolarity::Positive
                && matches!(self.seeds[0].target, SeedTarget::File(_));
            for (ix, term) in self.seeds.iter().enumerate() {
                chips.push(Self::render_seed_chip(ix, term, single_positive, cx));
            }
        }
        if self.options.mode != SearchMode::Hybrid {
            chips.push(render_option_chip(
                "search-chip-mode",
                format!("Mode: {}", self.options.mode.label()),
                cx.listener(|this, _, _, cx| this.set_mode(SearchMode::Hybrid, cx)),
                cx,
            ));
        }
        if self.options.sensitivity != Sensitivity::Balanced {
            chips.push(render_option_chip(
                "search-chip-sensitivity",
                format!("Sensitivity: {}", self.options.sensitivity.label()),
                cx.listener(|this, _, _, cx| this.set_sensitivity(Sensitivity::Balanced, cx)),
                cx,
            ));
        }
        if self.options.size != SizeFilter::Any {
            chips.push(render_option_chip(
                "search-chip-size",
                format!("Size: {}", self.options.size.label()),
                cx.listener(|this, _, _, cx| this.set_size_filter(SizeFilter::Any, cx)),
                cx,
            ));
        }
        if self.options.modified != ModifiedFilter::Any {
            chips.push(render_option_chip(
                "search-chip-modified",
                self.options.modified.label().to_owned(),
                cx.listener(|this, _, _, cx| this.set_modified_filter(ModifiedFilter::Any, cx)),
                cx,
            ));
        }
        if self.options.limit != ResultLimit::Top100 {
            chips.push(render_option_chip(
                "search-chip-limit",
                self.options.limit.label().to_owned(),
                cx.listener(|this, _, _, cx| this.set_result_limit(ResultLimit::Top100, cx)),
                cx,
            ));
        }
        (!chips.is_empty()).then(|| {
            h_flex()
                .id("search-active-chips")
                .test_support()
                .w_full()
                .items_center()
                .flex_wrap()
                .gap_1p5()
                .children(chips)
                .into_any_element()
        })
    }

    fn render_concept_chip(
        concept: &crate::persist::SavedConcept,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let name: SharedString = concept.name.clone().into();
        let counts: SharedString = if concept.negatives.is_empty() {
            format!("+{}", concept.positives.len()).into()
        } else {
            format!(
                "+{} / −{}",
                concept.positives.len(),
                concept.negatives.len()
            )
            .into()
        };
        let aria: SharedString = format!("Concept: {} ({counts})", concept.name).into();
        h_flex()
            .id("search-concept-chip")
            .test_support()
            .role(Role::Group)
            .aria_label(aria)
            .max_w_full()
            .items_center()
            .gap_1p5()
            .pl_2()
            .pr_1()
            .py_0p5()
            .rounded_full()
            .bg(theme
                .primary
                .opacity(if theme.is_dark() { 0.22 } else { 0.14 }))
            .border_1()
            .border_color(theme.primary.opacity(0.45))
            .child(
                Icon::new(Icons::BrainCircuit)
                    .size_3p5()
                    .text_color(theme.primary),
            )
            .child(
                div()
                    .min_w_0()
                    .max_w(px(260.))
                    .truncate()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.foreground)
                    .child(name),
            )
            .child(
                div()
                    .font_features(TABULAR_FIGURES.clone())
                    .text_size(px(10.))
                    .text_color(theme.muted_foreground)
                    .child(counts),
            )
            .child(
                Button::new("search-concept-clear")
                    .xsmall()
                    .compact()
                    .ghost()
                    .icon(IconName::Close)
                    .tooltip("Exit Concept")
                    .accessibility_label("Exit Concept")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.clear_active_concept(cx);
                    })),
            )
            .into_any_element()
    }

    fn render_seed_chip(
        ix: usize,
        term: &SeedTerm,
        single_positive_file: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let name: SharedString = term.target.display_name().into();
        let positive = term.polarity == SeedPolarity::Positive;
        let media_icon = match &term.target {
            SeedTarget::ClipboardImage { .. } => Some(Icons::Image),
            SeedTarget::AudioSlice { .. } => Some(Icons::AudioWaveform),
            SeedTarget::File(_) => None,
        };
        let aria: SharedString = if single_positive_file {
            format!("Similar to: {name}").into()
        } else if positive {
            format!("More like: {name}").into()
        } else {
            format!("Less like: {name}").into()
        };
        let (accent, polarity_icon, polarity_tip) = if positive {
            (theme.primary, Icons::Plus, "Switch to exclude (−)")
        } else {
            (theme.danger, Icons::Minus, "Switch to include (+)")
        };
        let (chip_id, clear_id) = if ix == 0 {
            (
                gpui_kit::ElementId::Name("search-seed-chip".into()),
                gpui_kit::ElementId::Name("search-seed-clear".into()),
            )
        } else {
            (
                gpui_kit::ElementId::from(("search-seed-chip", ix)),
                gpui_kit::ElementId::from(("search-seed-clear", ix)),
            )
        };
        h_flex()
            .id(chip_id)
            .test_support()
            .role(Role::Group)
            .aria_label(aria)
            .max_w_full()
            .items_center()
            .gap_1()
            .pl_1()
            .pr_1()
            .py_0p5()
            .rounded_full()
            .bg(accent.opacity(if theme.is_dark() { 0.16 } else { 0.12 }))
            .border_1()
            .border_color(accent.opacity(0.38))
            .child(
                Button::new(("search-seed-polarity", ix))
                    .xsmall()
                    .compact()
                    .ghost()
                    .icon(Icon::new(polarity_icon).size_3().text_color(accent))
                    .tooltip(polarity_tip)
                    .accessibility_label(polarity_tip)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_seed_polarity(ix, cx);
                    })),
            )
            .when(single_positive_file, |chip| {
                chip.child(
                    Icon::new(Icons::Sparkles)
                        .size_3p5()
                        .text_color(theme.primary),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("Similar to:"),
                )
            })
            .when_some(media_icon, |chip, icon| {
                chip.child(Icon::new(icon).size_3p5().text_color(accent))
            })
            .child(
                div()
                    .min_w_0()
                    .max_w(px(320.))
                    .truncate()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.foreground)
                    .child(name),
            )
            .child(
                Button::new(clear_id)
                    .xsmall()
                    .compact()
                    .ghost()
                    .icon(IconName::Close)
                    .tooltip("Remove seed")
                    .accessibility_label("Remove seed")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.remove_seed(ix, cx);
                    })),
            )
            .into_any_element()
    }

    fn render_controls(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let searching = self.is_searching();
        v_flex()
            .relative()
            .flex_shrink_0()
            .px_4()
            .pt_3()
            .pb_2p5()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .child(self.render_input_row(searching, cx))
            .children(self.render_active_chips(cx))
            .child(self.render_filter_row(cx))
            .when(searching, |header| {
                header.child(
                    div().absolute().bottom_0().left_0().right_0().child(
                        Progress::new("search-loading-bar")
                            .loading(true)
                            .h(px(2.))
                            .rounded_none(),
                    ),
                )
            })
    }

    fn render_input_row(&self, searching: bool, cx: &Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let has_input = !self.input.read(cx).value().is_empty() || !self.seeds.is_empty();
        let prefix = if searching {
            Spinner::new()
                .xsmall()
                .color(theme.primary)
                .into_any_element()
        } else {
            Icon::new(IconName::Search)
                .size_4()
                .text_color(theme.muted_foreground)
                .into_any_element()
        };
        let input = Input::new(&self.input)
            .id("stage-search-input")
            .large()
            .prefix(prefix)
            .cleanable(false)
            .when(has_input, |field| {
                field.suffix(
                    Button::new("search-clear")
                        .xsmall()
                        .ghost()
                        .icon(IconName::Close)
                        .label("Clear")
                        .tooltip("Clear search (Esc)")
                        .accessibility_label("Clear search")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.clear_search(window, cx);
                        })),
                )
            });

        h_flex()
            .w_full()
            .items_center()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .key_context(SEARCH_INPUT)
                    .on_action(cx.listener(Self::cancel_input))
                    .capture_key_down(cx.listener(Self::input_key_down))
                    .child(input),
            )
            .when(has_input && self.fits_a_smart_view(), |row| {
                row.child(
                    Button::new("search-pin-view")
                        .small()
                        .ghost()
                        .icon(Icons::Pin)
                        .label("Pin")
                        .tooltip("Pin Smart View")
                        .accessibility_label("Pin Smart View")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.pin_current_view(cx);
                        })),
                )
            })
            .when(
                self.has_positive_file_seed() && self.active_concept_id.is_none(),
                |row| {
                    row.child(
                        Button::new("search-save-concept")
                            .small()
                            .ghost()
                            .icon(Icons::BrainCircuit)
                            .label("Concept")
                            .tooltip("Train Concept")
                            .accessibility_label("Train Concept")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.save_current_concept(cx);
                            })),
                    )
                },
            )
            .child(
                Button::new("search-paste-image")
                    .small()
                    .ghost()
                    .icon(Icons::Clipboard)
                    .tooltip("Paste image or file")
                    .accessibility_label("Paste image or file")
                    .on_click(cx.listener(|this, _, window, cx| {
                        let _pasted = this.paste_clipboard_seed(window, cx);
                    })),
            )
            .child(
                Button::new("search-close")
                    .small()
                    .ghost()
                    .label("Done")
                    .tooltip("Close search (Esc)")
                    .accessibility_label("Close search")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.close_search(cx);
                    })),
            )
    }

    fn render_filter_row(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        h_flex()
            .w_full()
            .items_center()
            .justify_between()
            .gap_2()
            .flex_wrap()
            .child(
                h_flex()
                    .items_center()
                    .flex_wrap()
                    .gap_2()
                    .child(self.render_scope_menu(cx))
                    .child(self.render_kind_tabs(cx))
                    .child(self.render_mode_menu(cx))
                    .child(self.render_filters_menu(cx))
                    .when(self.has_active_filters(), |row| {
                        row.child(
                            Button::new("search-reset-filters")
                                .xsmall()
                                .ghost()
                                .label("Reset")
                                .tooltip("Reset all filters")
                                .accessibility_label("Reset filters")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.reset_filters(cx);
                                })),
                        )
                    }),
            )
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .children(self.render_status(cx))
                    .child(self.render_grouping_menu(cx))
                    .child(self.render_sort_menu(cx))
                    .child(self.render_layout_toggle(cx)),
            )
    }

    fn render_mode_menu(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let entity = cx.entity();
        let options = self.options;
        let theme = cx.theme();
        let custom =
            options.mode != SearchMode::Hybrid || options.sensitivity != Sensitivity::Balanced;
        let label = if options.sensitivity == Sensitivity::Balanced {
            options.mode.label().to_owned()
        } else {
            format!("{} · {}", options.mode.label(), options.sensitivity.label())
        };
        let icon_color = if options.mode == SearchMode::Exact {
            theme.muted_foreground
        } else {
            theme.primary
        };
        Button::new("search-mode")
            .small()
            .ghost()
            .selected(custom)
            .icon(Icon::new(Icons::Sparkles).size_3p5().text_color(icon_color))
            .label(label.clone())
            .accessibility_label(format!("Search mode: {label}"))
            .tooltip("Match mode & sensitivity")
            .dropdown_menu_with_anchor(Anchor::TopLeft, move |mut menu, _, _| {
                menu = menu.label("Match Mode");
                for mode in SearchMode::ALL {
                    let entity = entity.clone();
                    menu = menu.item(
                        PopupMenuItem::new(mode.menu_label())
                            .checked(options.mode == mode)
                            .on_click(move |_, _, cx| {
                                entity.update(cx, |this, cx| this.set_mode(mode, cx));
                            }),
                    );
                }
                menu = menu.separator().label("Semantic Sensitivity");
                for sensitivity in Sensitivity::ALL {
                    let entity = entity.clone();
                    menu = menu.item(
                        PopupMenuItem::new(sensitivity.label())
                            .checked(options.sensitivity == sensitivity)
                            .on_click(move |_, _, cx| {
                                entity.update(cx, |this, cx| this.set_sensitivity(sensitivity, cx));
                            }),
                    );
                }
                menu.separator().menu(
                    "Index Settings…",
                    Box::new(crate::keys::ManageContentSearch),
                )
            })
    }

    fn render_filters_menu(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let entity = cx.entity();
        let options = self.options;
        let count = options.filter_count();
        let label = if count > 0 {
            format!("Filters · {count}")
        } else {
            "Filters".to_owned()
        };
        Button::new("search-filters")
            .small()
            .ghost()
            .selected(count > 0)
            .icon(Icons::ListFilter)
            .label(label.clone())
            .accessibility_label(label)
            .dropdown_menu_with_anchor(Anchor::TopLeft, move |mut menu, _, _| {
                menu = menu.label("File Size");
                for size in SizeFilter::ALL {
                    let entity = entity.clone();
                    menu = menu.item(
                        PopupMenuItem::new(size.label())
                            .checked(options.size == size)
                            .on_click(move |_, _, cx| {
                                entity.update(cx, |this, cx| this.set_size_filter(size, cx));
                            }),
                    );
                }
                menu = menu.separator().label("Modified");
                for modified in ModifiedFilter::ALL {
                    let entity = entity.clone();
                    menu = menu.item(
                        PopupMenuItem::new(modified.label())
                            .checked(options.modified == modified)
                            .on_click(move |_, _, cx| {
                                entity
                                    .update(cx, |this, cx| this.set_modified_filter(modified, cx));
                            }),
                    );
                }
                menu = menu.separator().label("Results");
                for limit in ResultLimit::ALL {
                    let entity = entity.clone();
                    menu = menu.item(
                        PopupMenuItem::new(limit.label())
                            .checked(options.limit == limit)
                            .on_click(move |_, _, cx| {
                                entity.update(cx, |this, cx| this.set_result_limit(limit, cx));
                            }),
                    );
                }
                if count > 0 {
                    let reset_entity = entity.clone();
                    menu = menu
                        .separator()
                        .item(
                            PopupMenuItem::new("Reset Filters").on_click(move |_, _, cx| {
                                reset_entity.update(cx, StageSearch::reset_metadata_filters);
                            }),
                        );
                }
                menu
            })
    }

    fn render_scope_menu(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let entity = cx.entity();
        let scope = self.scope.clone();
        let roots = self.state.read(cx).root_folders();
        let browsed = self
            .browsed_folder
            .clone()
            .filter(|dir| !roots.iter().any(|r| r == dir));
        let label = scope_label(&scope);
        Button::new("search-scope")
            .small()
            .ghost()
            .icon(
                Icon::new(Icons::Folder)
                    .size_3p5()
                    .text_color(cx.theme().info),
            )
            .label(label.clone())
            .accessibility_label(label)
            .tooltip("Search scope")
            .dropdown_menu_with_anchor(Anchor::TopLeft, move |mut menu, _, _| {
                let all_entity = entity.clone();
                menu = menu.item(
                    PopupMenuItem::new("All Folders")
                        .checked(scope == SearchScope::AllFolders)
                        .on_click(move |_, _, cx| {
                            all_entity
                                .update(cx, |this, cx| this.set_scope(SearchScope::AllFolders, cx));
                        }),
                );
                if let Some(dir) = &browsed {
                    let sub_entity = entity.clone();
                    let sub_path = dir.clone();
                    let name = folder_name(dir);
                    menu = menu.separator().item(
                        PopupMenuItem::new(format!("Current Folder ({name})"))
                            .checked(scope == SearchScope::Folder(dir.clone()))
                            .on_click(move |_, _, cx| {
                                sub_entity.update(cx, |this, cx| {
                                    this.set_scope(SearchScope::Folder(sub_path.clone()), cx);
                                });
                            }),
                    );
                }
                if !roots.is_empty() {
                    menu = menu.separator();
                    for root in &roots {
                        let root_entity = entity.clone();
                        let root_path = root.clone();
                        menu = menu.item(
                            PopupMenuItem::new(folder_name(root))
                                .checked(scope == SearchScope::Folder(root.clone()))
                                .on_click(move |_, _, cx| {
                                    root_entity.update(cx, |this, cx| {
                                        this.set_scope(SearchScope::Folder(root_path.clone()), cx);
                                    });
                                }),
                        );
                    }
                }
                menu
            })
    }

    fn render_kind_tabs(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let selected = KINDS
            .iter()
            .position(|(k, _)| *k == self.kind)
            .unwrap_or_default();
        div()
            .id("search-kind")
            .test_support()
            .capture_any_mouse_down(|_, window, _| window.prevent_default())
            .child(
                TabBar::new("search-kind-tabs")
                    .segmented()
                    .small()
                    .selected_index(selected)
                    .on_click(cx.listener(|this, ix: &usize, _, cx| {
                        if let Some((kind, _)) = KINDS.get(*ix) {
                            this.set_kind(*kind, cx);
                        }
                    }))
                    .children(KINDS.map(|(_, label)| Tab::new().label(label))),
            )
    }

    pub(super) fn search_error(&self, cx: &App) -> Option<SharedString> {
        let searches = self.has_active_query(cx);
        let unreadable = searches && matches!(self.vectors, ResultVectors::Unreadable);
        let unlearned = self.unlearned.as_ref();
        let unlearned = unlearned.filter(|(about, _)| *about == self.searched(cx));
        self.error
            .clone()
            .map(SharedString::from)
            .or_else(|| unlearned.map(|(_, why)| why.clone()))
            .or_else(|| unreadable.then(|| "Couldn't read search index".into()))
    }

    fn render_status(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let theme = cx.theme();
        let searches = self.has_active_query(cx);
        if let Some(text) = self.search_error(cx) {
            return Some(
                div()
                    .id("search-status")
                    .test_support()
                    .role(Role::Status)
                    .aria_label(text.clone())
                    .text_xs()
                    .text_color(theme.danger)
                    .child(text)
                    .into_any_element(),
            );
        }
        if !searches {
            return None;
        }
        let count = self.visible.len();
        let capped = self.results.capped && count >= self.options.limit.count();
        let matches_label = if count == 1 {
            "1 match".to_owned()
        } else if capped {
            format!("{}+ matches", grouped(count))
        } else {
            format!("{} matches", grouped(count))
        };
        let mut label = if self.is_searching() {
            if count == 0 {
                "Searching…".to_owned()
            } else {
                format!("{matches_label} · Refining…")
            }
        } else if self.results.indexed > 0 {
            format!(
                "{matches_label} · {} indexed",
                grouped(self.results.indexed)
            )
        } else {
            matches_label
        };
        if matches!(self.vectors, ResultVectors::NothingIndexed) {
            label.push_str(" · No indexed files");
        }
        if !self.is_searching() && self.results.unscanned_images > 0 {
            label.push_str(" · ");
            label.push_str(&grouped(self.results.unscanned_images));
            label.push_str(" images not scanned");
        }
        let text: SharedString = label.into();
        Some(
            div()
                .id("search-status")
                .test_support()
                .role(Role::Status)
                .aria_label(text.clone())
                .font_features(TABULAR_FIGURES.clone())
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(text)
                .into_any_element(),
        )
    }

    fn render_grouping_menu(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let entity = cx.entity();
        let current = self.groups.mode();
        let active = current != ResultGrouping::None;
        let theme = cx.theme();
        Button::new("search-grouping")
            .small()
            .ghost()
            .selected(active)
            .icon(Icon::new(Icons::Layers).size_3p5().text_color(if active {
                theme.primary
            } else {
                theme.muted_foreground
            }))
            .label(current.label())
            .accessibility_label(format!("Grouping: {}", current.menu_label()))
            .tooltip("Group results")
            .dropdown_menu_with_anchor(Anchor::TopRight, move |mut menu, _, _| {
                menu = menu.label("Group Results");
                for mode in ResultGrouping::ALL {
                    let entity = entity.clone();
                    menu = menu.item(
                        PopupMenuItem::new(mode.menu_label())
                            .checked(current == mode)
                            .on_click(move |_, _, cx| {
                                entity.update(cx, |this, cx| this.set_grouping(mode, cx));
                            }),
                    );
                }
                menu
            })
    }

    fn render_sort_menu(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let entity = cx.entity();
        let current = self.order;
        Button::new("search-sort")
            .small()
            .ghost()
            .icon(Icons::ArrowUpDown)
            .label(current.label())
            .tooltip("Sort results")
            .accessibility_label(format!("Sort: {}", current.label()))
            .dropdown_menu_with_anchor(Anchor::TopRight, move |mut menu, _, _| {
                for order in Order::ALL {
                    let entity = entity.clone();
                    menu = menu.item(
                        PopupMenuItem::new(order.label())
                            .checked(current == order)
                            .on_click(move |_, _, cx| {
                                entity.update(cx, |this, cx| this.set_order(order, cx));
                            }),
                    );
                }
                menu
            })
    }

    fn render_layout_toggle(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let layout = self.layout;
        ButtonGroup::new("search-layout")
            .small()
            .compact()
            .child(
                Button::new("search-layout-grid")
                    .icon(Icons::LayoutGrid)
                    .tooltip("Grid view")
                    .accessibility_label("Grid view")
                    .selected(layout == SearchLayout::Grid)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.set_layout(SearchLayout::Grid, cx);
                    })),
            )
            .child(
                Button::new("search-layout-list")
                    .icon(Icons::List)
                    .tooltip("List view")
                    .accessibility_label("List view")
                    .selected(layout == SearchLayout::List)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.set_layout(SearchLayout::List, cx);
                    })),
            )
    }

    fn render_model_banner(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let bg = theme
            .muted
            .opacity(if theme.is_dark() { 0.45 } else { 0.55 });
        let (left, right) = match &self.banner.download {
            Some(ActiveDownload {
                for_media,
                state:
                    ModelDownloadState::Progress {
                        bytes,
                        total,
                        status,
                    },
            }) => Self::render_download_progress(*for_media, *bytes, *total, status.as_deref(), cx),
            Some(ActiveDownload {
                for_media,
                state: ModelDownloadState::Error(error),
            }) => Self::render_download_error(*for_media, error.clone(), cx),
            None if self.banner.core == BannerState::Installed => {
                Self::render_media_download_offer(self.settings.profile, cx)
            }
            None => Self::render_download_offer(self.settings, cx),
        };
        h_flex()
            .id("search-model-banner")
            .test_support()
            .flex_shrink_0()
            .w_full()
            .px_4()
            .py_2()
            .gap_3()
            .items_center()
            .justify_between()
            .bg(bg)
            .border_b_1()
            .border_color(theme.border)
            .child(left)
            .child(right)
    }

    fn render_download_progress(
        for_media: bool,
        bytes: u64,
        total: u64,
        status: Option<&str>,
        cx: &Context<Self>,
    ) -> (AnyElement, AnyElement) {
        let theme = cx.theme();
        let noun = if for_media { "media encoder" } else { "model" };
        let label = status.map_or_else(
            || {
                format!(
                    "Downloading {noun} · {} of {}",
                    format_size(bytes),
                    format_size(total)
                )
            },
            str::to_owned,
        );
        let progress = if status.is_some() {
            Progress::new("model-progress").loading(true).xsmall()
        } else {
            #[expect(
                clippy::cast_precision_loss,
                clippy::cast_possible_truncation,
                reason = "download progress percentage is clamped to 0..=100 for coarse display"
            )]
            let pct = ((bytes as f64 / total as f64) * 100.0).clamp(0.0, 100.0) as f32;
            Progress::new("model-progress").value(pct).xsmall()
        };
        let left = h_flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .gap_3()
            .child(
                div()
                    .text_xs()
                    .font_features(TABULAR_FIGURES.clone())
                    .text_color(theme.foreground)
                    .child(label),
            )
            .child(div().w(px(140.)).child(progress))
            .into_any_element();
        let right = Button::new("search-cancel-download")
            .xsmall()
            .ghost()
            .label("Pause")
            .on_click(cx.listener(|_, _, _, cx| {
                cx.emit(StageSearchEvent::CancelDownload);
            }))
            .into_any_element();
        (left, right)
    }

    fn render_download_error(
        for_media: bool,
        error: String,
        cx: &Context<Self>,
    ) -> (AnyElement, AnyElement) {
        let left = div()
            .flex_1()
            .min_w_0()
            .truncate()
            .text_xs()
            .text_color(cx.theme().danger)
            .child(error)
            .into_any_element();
        let right = h_flex()
            .items_center()
            .gap_1()
            .child(
                Button::new("search-download-model")
                    .xsmall()
                    .primary()
                    .label("Retry")
                    .on_click(cx.listener(|_, _, _, cx| {
                        cx.emit(StageSearchEvent::RetryDownload);
                    })),
            )
            .child(
                Button::new("search-dismiss-banner")
                    .xsmall()
                    .ghost()
                    .icon(IconName::Close)
                    .tooltip("Dismiss")
                    .accessibility_label("Dismiss")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.banner.download = None;
                        if for_media {
                            this.banner.media = BannerState::Dismissed;
                        } else {
                            this.banner.core = BannerState::Dismissed;
                        }
                        cx.notify();
                    })),
            )
            .into_any_element();
        (left, right)
    }

    fn render_download_offer(
        settings: crate::SearchSettings,
        cx: &Context<Self>,
    ) -> (AnyElement, AnyElement) {
        let theme = cx.theme();
        let size = search::total(settings.profile, settings.media_enabled);
        let left = h_flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .gap_2()
            .child(
                Icon::new(Icons::Database)
                    .size_3p5()
                    .text_color(theme.muted_foreground),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!(
                        "Semantic model · {} · {}",
                        settings.profile.label(),
                        format_size(size)
                    )),
            )
            .into_any_element();
        let right = h_flex()
            .items_center()
            .gap_1()
            .child(
                Button::new("search-download-model")
                    .xsmall()
                    .primary()
                    .label("Download Model")
                    .on_click(cx.listener(|_, _, _, cx| {
                        cx.emit(StageSearchEvent::DownloadModel);
                    })),
            )
            .child(
                Button::new("search-dismiss-banner")
                    .xsmall()
                    .ghost()
                    .icon(IconName::Close)
                    .tooltip("Dismiss")
                    .accessibility_label("Dismiss")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.banner.core = BannerState::Dismissed;
                        cx.notify();
                    })),
            )
            .into_any_element();
        (left, right)
    }

    fn render_media_download_offer(
        profile: crate::ModelProfile,
        cx: &Context<Self>,
    ) -> (AnyElement, AnyElement) {
        let theme = cx.theme();
        let size = format_size(search::media_total(profile));
        let left = h_flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .gap_2()
            .child(
                Icon::new(Icons::Image)
                    .size_3p5()
                    .text_color(theme.muted_foreground),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!("Media encoder · {size}")),
            )
            .into_any_element();
        let right = h_flex()
            .items_center()
            .gap_1()
            .child(
                Button::new("search-download-media")
                    .xsmall()
                    .primary()
                    .label("Download Media")
                    .on_click(cx.listener(|_, _, _, cx| {
                        cx.emit(StageSearchEvent::DownloadMedia);
                    })),
            )
            .child(
                Button::new("search-dismiss-banner")
                    .xsmall()
                    .ghost()
                    .icon(IconName::Close)
                    .tooltip("Dismiss")
                    .accessibility_label("Dismiss")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.banner.media = BannerState::Dismissed;
                        cx.notify();
                    })),
            )
            .into_any_element();
        (left, right)
    }

    fn render_body(&mut self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let query_empty = !self.has_active_query(cx);
        let has_hits = !self.visible.is_empty();
        let container = div()
            .id("search-results")
            .test_support()
            .track_focus(&self.focus_handle)
            .key_context(SEARCH_RESULTS)
            .on_action(cx.listener(Self::focus_previous))
            .on_action(cx.listener(Self::focus_next))
            .on_action(cx.listener(Self::focus_above))
            .on_action(cx.listener(Self::focus_below))
            .on_action(cx.listener(Self::focus_first))
            .on_action(cx.listener(Self::focus_last))
            .on_action(cx.listener(Self::focus_page_up))
            .on_action(cx.listener(Self::focus_page_down))
            .on_action(cx.listener(Self::open_selected))
            .on_action(cx.listener(Self::present_selected))
            .on_action(cx.listener(Self::cancel_results))
            .relative()
            .flex_1()
            .min_h_0()
            .w_full();

        if query_empty {
            return container.child(self.render_prompt_empty(cx));
        }
        if !has_hits && self.is_searching() {
            return container.child(self.render_loading_skeleton(cx));
        }
        if !has_hits {
            if let Some(error) = self.search_error(cx) {
                return container.child(self.render_search_error(error, cx));
            }
            return container.child(self.render_no_matches(cx));
        }

        let list = self.layout == SearchLayout::List;
        let container = container
            .role(if list { Role::List } else { Role::Grid })
            .aria_label("Search results")
            .when_some(self.grid.filter(|_| !list), |results, grid| {
                let groups = self.groups.layout();
                let rows = groups.map_or(grid.rows, |groups| groups.rows.len());
                results.aria_row_count(rows).aria_column_count(grid.columns)
            });
        if self.groups.found().is_some() {
            let entity = cx.entity();
            return container
                .child(container_query(move |size, window, cx| {
                    let scale = window.scale_factor();
                    entity.update(cx, |this, cx| this.render_groups(size, scale, cx))
                }))
                .vertical_scrollbar(self.groups.scroll());
        }

        let entity = cx.entity();
        let scroll = self.scroll.clone();
        let count = self.visible.len();
        let layout = self.layout;
        container.child(container_query(move |size, window, cx| {
            let grid = result_grid(layout, size, count, window.scale_factor());
            entity.update(cx, |this, _| this.grid = Some(grid));
            let rows = grid.rows;
            let list_entity = entity.clone();
            div()
                .relative()
                .size_full()
                .child(
                    uniform_list("search-rows", rows, move |range, window, cx| {
                        list_entity.update(cx, |this, cx| this.render_rows(range, grid, window, cx))
                    })
                    .track_scroll(&scroll)
                    .size_full()
                    .when(layout == SearchLayout::Grid, |l| l.pb(GAP)),
                )
                .vertical_scrollbar(&scroll)
        }))
    }

    fn render_loading_skeleton(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let body = match self.layout {
            SearchLayout::Grid => h_flex()
                .flex_wrap()
                .p(GAP)
                .gap(GAP)
                .children((0..6).map(|_| {
                    v_flex()
                        .w(px(196.))
                        .gap_1p5()
                        .child(Skeleton::new().w_full().h(px(140.)).rounded(theme.radius))
                        .child(Skeleton::new().w(px(136.)).h(px(12.)).rounded_sm())
                        .child(
                            Skeleton::new()
                                .secondary()
                                .w(px(88.))
                                .h(px(10.))
                                .rounded_sm(),
                        )
                }))
                .into_any_element(),
            SearchLayout::List => v_flex()
                .w_full()
                .children((0..5).map(|_| {
                    h_flex()
                        .w_full()
                        .h(LIST_ROW_HEIGHT)
                        .px_4()
                        .gap_3()
                        .items_center()
                        .border_b_1()
                        .border_color(theme.border.opacity(0.6))
                        .child(Skeleton::new().w(px(48.)).h(px(36.)).rounded(theme.radius))
                        .child(
                            v_flex()
                                .flex_1()
                                .gap_1p5()
                                .child(Skeleton::new().w(px(200.)).h(px(13.)).rounded_sm())
                                .child(
                                    Skeleton::new()
                                        .secondary()
                                        .w(px(300.))
                                        .h(px(10.))
                                        .rounded_sm(),
                                ),
                        )
                        .child(
                            Skeleton::new()
                                .secondary()
                                .w(px(48.))
                                .h(px(11.))
                                .rounded_sm(),
                        )
                }))
                .into_any_element(),
        };
        div()
            .id("search-skeleton")
            .test_support()
            .size_full()
            .overflow_hidden()
            .child(body)
            .into_any_element()
    }

    fn render_prompt_empty(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let has_recent = !self.recent_queries.is_empty();
        let recent = has_recent.then(|| {
            v_flex()
                .id("search-recent")
                .test_support()
                .items_center()
                .gap_2()
                .max_w(px(520.))
                .child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.muted_foreground)
                                .child("Recent"),
                        )
                        .child(
                            Button::new("search-recent-clear")
                                .xsmall()
                                .ghost()
                                .label("Clear")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.clear_recent(cx);
                                })),
                        ),
                )
                .child(h_flex().flex_wrap().justify_center().gap_1p5().children(
                    self.recent_queries.iter().enumerate().map(|(ix, query)| {
                        let value = query.clone();
                        Button::new(("search-recent-item", ix))
                            .small()
                            .outline()
                            .label(value.clone())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.apply_recent(value.clone(), window, cx);
                            }))
                    }),
                ))
        });
        div()
            .id("search-idle")
            .test_support()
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
                                        Icon::new(IconName::Search)
                                            .size_4()
                                            .text_color(theme.muted_foreground),
                                    ),
                            )
                            .title(EmptyTitle::new().child("Search")),
                    )
                    .when_some(recent, |empty, section| {
                        empty.content(EmptyContent::new().child(section))
                    }),
            )
            .into_any_element()
    }

    fn render_search_error(&self, error: SharedString, cx: &Context<Self>) -> AnyElement {
        let retry_concept = self.active_concept_id.is_some();
        let actions = h_flex()
            .items_center()
            .justify_center()
            .gap_2()
            .child(
                Button::new("search-retry-error")
                    .small()
                    .label("Retry")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.error = None;
                        this.unlearned = None;
                        if retry_concept {
                            this.run_concept_search(cx);
                        } else {
                            this.run_search_with(true, true, cx);
                        }
                    })),
            )
            .child(
                Button::new("search-clear-empty")
                    .small()
                    .ghost()
                    .label("Clear Search")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.clear_search(window, cx);
                    })),
            );
        div()
            .id("search-error")
            .test_support()
            .role(Role::Alert)
            .aria_label(error.clone())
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
                                            .text_color(cx.theme().danger),
                                    ),
                            )
                            .title(EmptyTitle::new().child(error)),
                    )
                    .content(EmptyContent::new().child(actions)),
            )
            .into_any_element()
    }

    fn render_no_matches(&self, cx: &Context<Self>) -> AnyElement {
        let narrowed_scope = self.scope != SearchScope::AllFolders;
        let narrowed_kind = self.kind != KindFilter::All;
        let narrowed_options = !self.options.is_default();
        let mut actions = h_flex().items_center().flex_wrap().justify_center().gap_2();
        if narrowed_scope {
            actions = actions.child(
                Button::new("search-reset-scope")
                    .small()
                    .label("All Folders")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.set_scope(SearchScope::AllFolders, cx);
                    })),
            );
        }
        if narrowed_kind {
            actions = actions.child(
                Button::new("search-reset-kind")
                    .small()
                    .label("All Types")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.set_kind(KindFilter::All, cx);
                    })),
            );
        }
        if narrowed_options {
            actions = actions.child(
                Button::new("search-reset-options")
                    .small()
                    .label("Reset Filters")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.reset_options(cx);
                    })),
            );
        }
        actions = actions.child(
            Button::new("search-clear-empty")
                .small()
                .ghost()
                .label("Clear Search")
                .on_click(cx.listener(|this, _, window, cx| {
                    this.clear_search(window, cx);
                })),
        );
        div()
            .id("search-empty")
            .test_support()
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
                                        Icon::new(IconName::Search)
                                            .size_4()
                                            .text_color(cx.theme().muted_foreground),
                                    ),
                            )
                            .title(EmptyTitle::new().child("No matches")),
                    )
                    .content(EmptyContent::new().child(actions)),
            )
            .into_any_element()
    }

    fn render_rows(
        &mut self,
        range: Range<usize>,
        grid: Grid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        self.drawn = range.clone();
        self.queue_pump(window, cx);
        let (pass, count) = (self.pass(window, cx), self.visible.len());
        range
            .filter_map(|row| {
                let start = row * grid.columns;
                let results = (start..(start + grid.columns).min(count))
                    .map(|result| (result, SlotRole::Alone));
                self.render_result_row(row, results, grid, &pass, cx)
            })
            .collect()
    }

    /// The grouped results in a pane of this size, those on screen alone
    /// built.
    fn render_groups(
        &mut self,
        pane: gpui_kit::Size<Pixels>,
        scale: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let grid = result_grid(self.layout, pane, self.visible.len(), scale);
        self.grid = Some(grid);
        let metrics = RowMetrics {
            columns: grid.columns,
            width: pane.width,
            tiles_height: grid.row_height,
        };
        let Some(layout) = self.groups.lay_out(metrics) else {
            return div().into_any_element();
        };
        let sizes = Rc::clone(&layout.sizes);
        v_virtual_list(
            cx.entity(),
            "search-groups",
            sizes,
            move |this, rows, window, cx| this.render_group_rows(rows, &layout, grid, window, cx),
        )
        .track_scroll(self.groups.scroll())
        .pb(GAP)
        .into_any_element()
    }

    fn render_group_rows(
        &mut self,
        rows: Range<usize>,
        layout: &GroupLayout,
        grid: Grid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        self.drawn = rows.clone();
        self.queue_pump(window, cx);
        let pass = self.pass(window, cx);
        rows.filter_map(|row| match layout.rows.get(row)? {
            &GroupRow::Topic(ix) => {
                let (topic, closed) = self.groups.topic(ix)?;
                let search = cx.weak_entity();
                Some(topic_header(
                    ("search-topic-header", ix),
                    topic,
                    closed,
                    move |_, cx| {
                        let _alive = search.update(cx, |this, cx| {
                            this.groups.toggle_topic(ix);
                            cx.notify();
                        });
                    },
                    cx,
                ))
            }
            GroupRow::Tiles(slots) => {
                let slots = layout.slots[slots.clone()]
                    .iter()
                    .map(|slot| (slot.item, slot.role));
                self.render_result_row(row, slots, grid, &pass, cx)
            }
        })
        .collect()
    }

    /// What every card and row of this frame is drawn with.
    fn pass(&self, window: &Window, cx: &App) -> Pass {
        let state = self.state.read(cx);
        Pass {
            ring: self.ring && self.focus_handle.is_focused(window),
            any_selected: state.selected_count() > 0,
            roots: state.root_folders(),
            state: self.state.clone(),
        }
    }

    /// One row of results: cards side by side, or one result in a list.
    fn render_result_row(
        &mut self,
        row: usize,
        mut results: impl Iterator<Item = (usize, SlotRole)>,
        grid: Grid,
        pass: &Pass,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        if self.layout == SearchLayout::List {
            return results.find_map(|(ix, role)| self.build_list_row_element(ix, role, pass, cx));
        }
        let cards: Vec<AnyElement> = results
            .enumerate()
            .filter_map(|(column, (ix, role))| {
                self.build_grid_card_element(ix, role, (row, column), grid.tile, pass, cx)
            })
            .collect();
        Some(
            div()
                .id(("search-grid-row", row))
                .role(Role::Row)
                .h(grid.row_height)
                .w_full()
                .pt(GAP)
                .px(GAP)
                .flex()
                .gap(GAP)
                .children(cards)
                .into_any_element(),
        )
    }

    fn build_grid_card_element(
        &mut self,
        ix: usize,
        role: SlotRole,
        row_and_column: (usize, usize),
        tile_size: gpui_kit::Size<Pixels>,
        pass: &Pass,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let hit = self.visible.get(ix)?.clone();
        let path: Arc<Path> = hit.path.as_path().into();
        let mut look = if hit.path.is_absolute() {
            self.thumbs.get(&path)
        } else {
            Some(Look::Icon)
        };
        let hovered = self.hovered == Some(ix);
        if hovered
            && let Some((strip_path, strip_frames)) = &self.hover_strip
            && *strip_path == path
            && let Some(Look::Video { frames, .. }) = &mut look
        {
            frames.clone_from(strip_frames);
        }
        let node_info = self.node_check_info(&hit.path, cx);
        let focus = HitFocus::of(self.selected_drawn() == Some(ix), pass.ring);
        let active_actions = hovered || focus == HitFocus::Ringed;
        let reveal_check =
            active_actions || pass.any_selected || node_info.is_some_and(|(_, c)| c != Check::Off);
        let audition_state = hit.is_audio().then(|| {
            if self.audio_engine.is_playing_path(&path) {
                CardAudition::Playing
            } else if active_actions {
                CardAudition::Hovered
            } else {
                CardAudition::Hidden
            }
        });
        let scrub_index = self
            .scrub
            .and_then(|(s_ix, f_ix)| (s_ix == ix).then_some(f_ix));
        let show_similar =
            active_actions && hit.path.is_absolute() && !self.has_file_seed(&hit.path);
        Some(Self::render_grid_card(
            CardCtx {
                index: ix,
                row_and_column,
                hit,
                look,
                size: tile_size,
                focus,
                reveal_check,
                show_similar,
                stack: role,
                audition: audition_state,
                scrub_index,
                node_info,
                roots: &pass.roots,
                state_entity: &pass.state,
            },
            cx,
        ))
    }

    fn build_list_row_element(
        &mut self,
        ix: usize,
        role: SlotRole,
        pass: &Pass,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let hit = self.visible.get(ix)?.clone();
        let path: Arc<Path> = hit.path.as_path().into();
        let look = if (hit.is_image() || hit.is_audio() || hit.is_video()) && hit.path.is_absolute()
        {
            self.thumbs.get(&path)
        } else {
            None
        };
        let node_info = self.node_check_info(&hit.path, cx);
        let focus = HitFocus::of(self.selected_drawn() == Some(ix), pass.ring);
        let hovered = self.hovered == Some(ix);
        let reveal_check =
            hovered || pass.any_selected || node_info.is_some_and(|(_, c)| c != Check::Off);
        let audition_state = hit.is_audio().then(|| {
            if self.audio_engine.is_playing_path(&path) {
                CardAudition::Playing
            } else if hovered {
                CardAudition::Hovered
            } else {
                CardAudition::Hidden
            }
        });
        let show_similar = hovered && hit.path.is_absolute() && !self.has_file_seed(&hit.path);
        Some(Self::render_list_row(
            RowCtx {
                index: ix,
                hit,
                look,
                focus,
                reveal_check,
                show_similar,
                stack: role,
                audition: audition_state,
                node_info,
                roots: &pass.roots,
                state_entity: &pass.state,
            },
            cx,
        ))
    }

    fn node_check_info(&self, path: &Path, cx: &App) -> Option<(HeldNode, Check)> {
        let state = self.state.read(cx);
        let explorer = state.explorer()?;
        let tree = explorer.tree();
        let id = tree.find_abs(path)?;
        Some((tree.hold(id), explorer.check(id)))
    }

    fn render_grid_card(ctx: CardCtx<'_>, cx: &Context<Self>) -> AnyElement {
        let name = file_name(&ctx.hit.path);
        let is_cut = ctx.state_entity.read(cx).is_path_cut(&ctx.hit.path);
        let parent = relative_parent(&ctx.hit.path, ctx.roots);
        let badge = provenance_label(&ctx.hit);
        let ix = ctx.index;
        let frame = render_card_frame(&ctx, cx);
        let caption = render_card_caption(name.clone(), parent, badge, cx);
        let menu_state = ctx.state_entity.clone();
        let menu_search = cx.entity();
        let menu_node = ctx.node_info.map(|(node, _)| node);
        let menu_path = ctx.hit.path;
        let drag = search_hit_drag(&menu_state, &menu_path, menu_node);

        v_flex()
            .id(("search-hit", ix))
            .test_support()
            .role(Role::GridCell)
            .aria_label(name)
            .aria_selected(ctx.focus.is_selected())
            .aria_row_index(ctx.row_and_column.0)
            .aria_column_index(ctx.row_and_column.1)
            .when(
                ctx.focus.is_selected(),
                StatefulInteractiveElement::aria_active_descendant,
            )
            .flex_shrink_0()
            .w(ctx.size.width)
            .gap_1p5()
            .cursor_pointer()
            .when(is_cut, |card| card.opacity(0.45))
            .on_hover(cx.listener(move |this, hovered: &bool, window, cx| {
                this.set_hover(ix, *hovered, window, cx);
            }))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.open_hit(ix, false, cx);
            }))
            .when_some(drag, |card, drag| {
                card.on_drag(drag, crate::drag::preview)
                    .external_drag_payload(crate::drag::external_payload)
            })
            .context_menu(move |menu, _, cx| {
                build_hit_context_menu(menu, &menu_state, &menu_search, menu_node, &menu_path, cx)
            })
            .child(frame)
            .child(caption)
            .into_any_element()
    }

    fn render_list_row(ctx: RowCtx<'_>, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let name = file_name(&ctx.hit.path);
        let is_cut = ctx.state_entity.read(cx).is_path_cut(&ctx.hit.path);
        let ext = file_ext(&ctx.hit.path);
        let parent = relative_parent(&ctx.hit.path, ctx.roots);
        let badge = provenance_label(&ctx.hit);
        let size_el = render_list_size(ctx.hit.size, cx);
        let ix = ctx.index;
        let check = ctx.node_info.map(|(id, state)| {
            render_hit_checkbox(
                ("search-check", ix),
                &name,
                state,
                ctx.reveal_check,
                ctx.state_entity.clone(),
                id,
                cx,
            )
        });
        let thumb = render_list_thumb(ctx.look, &ext, cx);
        let timestamp_badge = matched_timestamp_label(&ctx.hit);
        let audition_btn = render_list_audition(ctx.audition, ix, &ctx.hit, cx);
        let similar_btns = ctx
            .show_similar
            .then(|| render_steering_buttons(ix, ctx.hit.path.clone(), cx));
        let snippet_line = ctx
            .hit
            .snippet
            .as_ref()
            .map(|snip| format!("L{} · {}", snip.line, snip.text.trim()));
        let menu_state = ctx.state_entity.clone();
        let menu_search = cx.entity();
        let menu_node = ctx.node_info.map(|(node, _)| node);
        let menu_path = ctx.hit.path;
        let drag = search_hit_drag(&menu_state, &menu_path, menu_node);
        let hover = theme
            .accent
            .opacity(if theme.is_dark() { 0.5 } else { 0.6 });
        let selected = ctx.focus.is_selected();

        h_flex()
            .id(("search-hit", ix))
            .test_support()
            .role(Role::ListItem)
            .aria_label(name.clone())
            .aria_selected(selected)
            .when(selected, StatefulInteractiveElement::aria_active_descendant)
            .w_full()
            .h(LIST_ROW_HEIGHT)
            .px_4()
            .gap_3()
            .items_center()
            .border_b_1()
            .border_color(theme.border.opacity(0.6))
            .cursor_pointer()
            .when(is_cut, |row| row.opacity(0.45))
            .when(selected, |row| row.bg(theme.accent))
            .when(!selected, |row| row.hover(move |s| s.bg(hover)))
            .when(ctx.focus == HitFocus::Ringed, |row| {
                row.border_2().border_color(theme.ring)
            })
            .on_hover(cx.listener(move |this, hovered: &bool, window, cx| {
                this.set_hover(ix, *hovered, window, cx);
            }))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.open_hit(ix, false, cx);
            }))
            .when_some(drag, |row, drag| {
                row.on_drag(drag, crate::drag::preview)
                    .external_drag_payload(crate::drag::external_payload)
            })
            .context_menu(move |menu, _, cx| {
                build_hit_context_menu(menu, &menu_state, &menu_search, menu_node, &menu_path, cx)
            })
            .when(ctx.stack == SlotRole::Member, |row| {
                row.pl_8()
                    .border_l_2()
                    .border_color(theme.primary.opacity(0.45))
            })
            .child(div().w_4().flex_shrink_0().children(check))
            .child(thumb)
            .child(render_list_meta(
                ix,
                name,
                parent,
                timestamp_badge,
                badge,
                snippet_line,
                cx,
            ))
            .when_some(ctx.stack.badge(), |row, (stack_id, count, expanded)| {
                row.child(render_search_stack_badge(stack_id, count, expanded, cx))
            })
            .children(similar_btns)
            .children(audition_btn)
            .child(size_el)
            .into_any_element()
    }
}

fn render_list_size(size: u64, cx: &Context<StageSearch>) -> impl IntoElement {
    let theme = cx.theme();
    let size_text: SharedString = format_size(size).into();
    div()
        .flex_shrink_0()
        .font_family(theme.mono_font_family.clone())
        .font_features(TABULAR_FIGURES.clone())
        .text_xs()
        .text_color(theme.muted_foreground)
        .child(size_text)
}

/// What every result of a frame is drawn with.
struct Pass {
    ring: bool,
    any_selected: bool,
    roots: Vec<PathBuf>,
    state: gpui_kit::Entity<crate::state::AppState>,
}

/// The grid of `count` results in a pane of this size.
fn result_grid(
    layout: SearchLayout,
    pane: gpui_kit::Size<Pixels>,
    count: usize,
    scale: f32,
) -> Grid {
    match layout {
        SearchLayout::Grid => {
            let mut grid = Grid::with_minimum(pane, count, scale, CARD_MIN_WIDTH);
            grid.row_height += CARD_EXTRA_CAPTION;
            grid
        }
        SearchLayout::List => Grid::list(pane, count, LIST_ROW_HEIGHT),
    }
}

fn render_list_audition(
    audition: Option<CardAudition>,
    ix: usize,
    hit: &Hit,
    cx: &Context<StageSearch>,
) -> Option<impl IntoElement + use<>> {
    let state = audition?;
    if matches!(state, CardAudition::Hidden) {
        return None;
    }
    let playing = matches!(state, CardAudition::Playing);
    let play_path: Arc<Path> = hit.path.as_path().into();
    let start_ms = hit.span.map_or(0, |s| s.start_ms);
    Some(render_audition_button(ix, playing, play_path, start_ms, cx))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HitFocus {
    Idle,
    Selected,
    Ringed,
}

impl HitFocus {
    const fn of(selected: bool, ring: bool) -> Self {
        match (selected, ring) {
            (false, _) => Self::Idle,
            (true, false) => Self::Selected,
            (true, true) => Self::Ringed,
        }
    }

    const fn is_selected(self) -> bool {
        !matches!(self, Self::Idle)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CardAudition {
    Hidden,
    Hovered,
    Playing,
}

struct CardCtx<'a> {
    index: usize,
    row_and_column: (usize, usize),
    hit: Hit,
    look: Option<Look>,
    size: gpui_kit::Size<Pixels>,
    focus: HitFocus,
    reveal_check: bool,
    show_similar: bool,
    stack: SlotRole,
    audition: Option<CardAudition>,
    scrub_index: Option<usize>,
    node_info: Option<(HeldNode, Check)>,
    roots: &'a [PathBuf],
    state_entity: &'a gpui_kit::Entity<crate::state::AppState>,
}

struct RowCtx<'a> {
    index: usize,
    hit: Hit,
    look: Option<Look>,
    focus: HitFocus,
    reveal_check: bool,
    show_similar: bool,
    stack: SlotRole,
    audition: Option<CardAudition>,
    node_info: Option<(HeldNode, Check)>,
    roots: &'a [PathBuf],
    state_entity: &'a gpui_kit::Entity<crate::state::AppState>,
}

fn render_card_frame(ctx: &CardCtx<'_>, cx: &Context<StageSearch>) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let ext = file_ext(&ctx.hit.path);
    let check_name = file_name(&ctx.hit.path);
    let check_overlay = ctx.node_info.map(|(id, check)| {
        render_hit_checkbox(
            ("search-check", ctx.index),
            &check_name,
            check,
            ctx.reveal_check,
            ctx.state_entity.clone(),
            id,
            cx,
        )
    });
    let audition_overlay = ctx.audition.and_then(|state| {
        if matches!(state, CardAudition::Hidden) {
            return None;
        }
        let playing = matches!(state, CardAudition::Playing);
        let play_path: Arc<Path> = ctx.hit.path.as_path().into();
        let start_ms = ctx.hit.span.map_or(0, |s| s.start_ms);
        Some(render_audition_button(
            ctx.index, playing, play_path, start_ms, cx,
        ))
    });
    let steering_overlay = ctx
        .show_similar
        .then(|| render_steering_buttons(ctx.index, ctx.hit.path.clone(), cx));
    let has_right_actions = steering_overlay.is_some() || audition_overlay.is_some();
    let preview = render_card_preview(
        ctx.index,
        &ctx.hit,
        &ext,
        ctx.look.clone(),
        ctx.scrub_index,
        ctx.size,
        cx,
    );
    div()
        .relative()
        .w_full()
        .h(ctx.size.height)
        .child(
            div()
                .relative()
                .size_full()
                .overflow_hidden()
                .rounded(theme.radius)
                .bg(if ctx.focus.is_selected() {
                    theme.accent
                } else {
                    theme.muted
                })
                .hover(|s| {
                    s.bg(theme
                        .accent
                        .opacity(if theme.is_dark() { 0.6 } else { 0.7 }))
                })
                .when(ctx.stack == SlotRole::Member, |frame| {
                    frame.border_1().border_color(theme.primary.opacity(0.55))
                })
                .children(preview)
                .children(render_card_top_left(check_overlay, ctx.stack.badge(), cx))
                .when(has_right_actions, |frame| {
                    frame.child(
                        h_flex()
                            .absolute()
                            .top_2()
                            .right_2()
                            .gap_1()
                            .children(steering_overlay)
                            .children(audition_overlay),
                    )
                }),
        )
        .when(ctx.focus == HitFocus::Ringed, |frame| {
            frame.child(
                div()
                    .id("search-ring")
                    .test_support()
                    .absolute()
                    .top(px(-3.))
                    .bottom(px(-3.))
                    .left(px(-3.))
                    .right(px(-3.))
                    .rounded(theme.radius + px(3.))
                    .border_2()
                    .border_color(theme.ring),
            )
        })
}

fn render_card_top_left(
    check_overlay: Option<impl IntoElement>,
    badge: Option<(usize, usize, bool)>,
    cx: &Context<StageSearch>,
) -> Option<AnyElement> {
    if check_overlay.is_none() && badge.is_none() {
        return None;
    }
    Some(
        h_flex()
            .absolute()
            .top_2()
            .left_2()
            .items_center()
            .gap_1p5()
            .children(check_overlay)
            .when_some(badge, |row, (stack_id, count, expanded)| {
                row.child(render_search_stack_badge(stack_id, count, expanded, cx))
            })
            .into_any_element(),
    )
}

fn render_card_caption(
    name: SharedString,
    parent: SharedString,
    badge: Option<SharedString>,
    cx: &App,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    v_flex()
        .w_full()
        .gap_0p5()
        .child(
            div()
                .h_4()
                .w_full()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .truncate()
                .text_color(theme.foreground)
                .child(name),
        )
        .child(
            h_flex()
                .h_4()
                .w_full()
                .items_center()
                .justify_between()
                .gap_1p5()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_xs()
                        .truncate()
                        .text_color(theme.muted_foreground)
                        .child(parent),
                )
                .when_some(badge, |row, text| row.child(provenance_pill(text, cx))),
        )
}

fn render_list_thumb(look: Option<Look>, ext: &str, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let inner = match look {
        Some(Look::Picture(image) | Look::Audio { image, .. }) => div()
            .size_full()
            .p_0p5()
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
                    .object_fit(ObjectFit::Cover),
            )
            .into_any_element(),
        _ => div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .child(
                Icon::new(file_icon(ext))
                    .size_4()
                    .text_color(theme.muted_foreground),
            )
            .into_any_element(),
    };
    div()
        .w(px(48.))
        .h(px(36.))
        .flex_shrink_0()
        .overflow_hidden()
        .rounded(theme.radius)
        .bg(theme.muted)
        .child(inner)
}

fn render_list_meta(
    ix: usize,
    name: SharedString,
    parent: SharedString,
    timestamp_badge: Option<SharedString>,
    badge: Option<SharedString>,
    snippet_line: Option<String>,
    cx: &App,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    v_flex()
        .flex_1()
        .min_w_0()
        .gap_0p5()
        .child(
            h_flex()
                .min_w_0()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .truncate()
                        .text_color(theme.foreground)
                        .child(name),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(parent),
                )
                .when_some(timestamp_badge, |row, ts| {
                    row.child(timestamp_pill(ix, ts, cx))
                })
                .when_some(badge, |row, text| row.child(provenance_pill(text, cx))),
        )
        .when_some(snippet_line, |col, snip| {
            col.child(
                div()
                    .id(("search-snippet", ix))
                    .test_support()
                    .w_full()
                    .truncate()
                    .font_family(theme.mono_font_family.clone())
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(snip),
            )
        })
}

fn render_option_chip(
    id: &'static str,
    label: String,
    on_clear: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let aria: SharedString = format!("Remove filter: {label}").into();
    h_flex()
        .id(id)
        .test_support()
        .role(Role::Group)
        .aria_label(label.clone())
        .items_center()
        .gap_1()
        .pl_2()
        .pr_0p5()
        .py_0p5()
        .rounded_full()
        .bg(theme
            .muted
            .opacity(if theme.is_dark() { 0.65 } else { 0.8 }))
        .border_1()
        .border_color(theme.border)
        .child(
            div()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child(label),
        )
        .child(
            Button::new((id, 1usize))
                .xsmall()
                .compact()
                .ghost()
                .icon(IconName::Close)
                .tooltip("Remove filter")
                .accessibility_label(aria)
                .on_click(on_clear),
        )
        .into_any_element()
}

fn build_hit_context_menu(
    menu: gpui_kit::component::menu::PopupMenu,
    state: &gpui_kit::Entity<crate::state::AppState>,
    search: &gpui_kit::Entity<StageSearch>,
    node: Option<HeldNode>,
    path: &Path,
    cx: &App,
) -> gpui_kit::component::menu::PopupMenu {
    let menu = match node {
        Some(node) => crate::context_menu::build_node_menu(
            menu,
            state,
            node,
            crate::context_menu::IndexMenuActions::default(),
            cx,
        ),
        None => crate::context_menu::build_path_menu(menu, state, path.to_path_buf(), cx),
    };
    append_steering_menu_items(menu, search, path)
}

fn append_steering_menu_items(
    menu: gpui_kit::component::menu::PopupMenu,
    search: &gpui_kit::Entity<StageSearch>,
    path: &Path,
) -> gpui_kit::component::menu::PopupMenu {
    let on_disk = path.is_absolute();
    let more_path = path.to_path_buf();
    let more_search = search.clone();
    let less_path = path.to_path_buf();
    let less_search = search.clone();
    menu.separator()
        .item(
            PopupMenuItem::new("More like this")
                .disabled(!on_disk)
                .on_click(move |_, _, cx| {
                    more_search.update(cx, |this, cx| {
                        this.steer_file_seed(more_path.clone(), SeedPolarity::Positive, cx);
                    });
                }),
        )
        .item(
            PopupMenuItem::new("Less like this")
                .disabled(!on_disk)
                .on_click(move |_, _, cx| {
                    less_search.update(cx, |this, cx| {
                        this.steer_file_seed(less_path.clone(), SeedPolarity::Negative, cx);
                    });
                }),
        )
}

fn render_steering_buttons(
    ix: usize,
    path: PathBuf,
    cx: &Context<StageSearch>,
) -> impl IntoElement + use<> {
    h_flex()
        .items_center()
        .gap_1()
        .child(render_steer_button(
            ("search-more", ix),
            Icons::Plus,
            "More like this",
            cx.theme().primary,
            path.clone(),
            SeedPolarity::Positive,
            cx,
        ))
        .child(render_steer_button(
            ("search-less", ix),
            Icons::Minus,
            "Less like this",
            cx.theme().danger,
            path.clone(),
            SeedPolarity::Negative,
            cx,
        ))
        .child(render_similar_button(ix, path, cx))
}

fn render_steer_button(
    id: (&'static str, usize),
    icon: Icons,
    label: &'static str,
    accent: gpui_kit::Hsla,
    path: PathBuf,
    polarity: SeedPolarity,
    cx: &Context<StageSearch>,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let key_path = path.clone();
    div()
        .id(id)
        .test_support()
        .role(Role::Button)
        .aria_label(label)
        .tab_index(0)
        .flex_shrink_0()
        .size_6()
        .rounded_full()
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .bg(theme.background.opacity(0.9))
        .border_1()
        .border_color(theme.border)
        .hover(move |s| s.border_color(accent).bg(theme.background))
        .tooltip(move |window, cx| Tooltip::new(label).build(window, cx))
        .on_mouse_down(MouseButton::Left, |_, window, cx| {
            cx.stop_propagation();
            window.prevent_default();
        })
        .on_click(cx.listener(move |this, _, _, cx| {
            cx.stop_propagation();
            this.steer_file_seed(path.clone(), polarity, cx);
        }))
        .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, _, cx| {
            if !ev.keystroke.modifiers.modified()
                && matches!(ev.keystroke.key.as_str(), "enter" | "space")
            {
                cx.stop_propagation();
                this.steer_file_seed(key_path.clone(), polarity, cx);
            }
        }))
        .child(Icon::new(icon).size_3().text_color(accent))
}

fn render_similar_button(
    ix: usize,
    path: PathBuf,
    cx: &Context<StageSearch>,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let key_path = path.clone();
    div()
        .id(("search-similar", ix))
        .test_support()
        .role(Role::Button)
        .aria_label("Find Similar")
        .tab_index(0)
        .flex_shrink_0()
        .size_6()
        .rounded_full()
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .bg(theme.background.opacity(0.9))
        .border_1()
        .border_color(theme.border)
        .hover(move |s| s.border_color(theme.primary).bg(theme.background))
        .tooltip(|window, cx| Tooltip::new("Find Similar").build(window, cx))
        .on_mouse_down(MouseButton::Left, |_, window, cx| {
            cx.stop_propagation();
            window.prevent_default();
        })
        .on_click(cx.listener(move |this, _, _, cx| {
            cx.stop_propagation();
            this.pivot_similar(path.clone(), cx);
        }))
        .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, _, cx| {
            if !ev.keystroke.modifiers.modified()
                && matches!(ev.keystroke.key.as_str(), "enter" | "space")
            {
                cx.stop_propagation();
                this.pivot_similar(key_path.clone(), cx);
            }
        }))
        .child(
            Icon::new(Icons::Sparkles)
                .size_3()
                .text_color(theme.primary),
        )
}

fn render_audition_button(
    ix: usize,
    playing: bool,
    path: Arc<Path>,
    start_ms: u64,
    cx: &Context<StageSearch>,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let icon = if playing { Icons::Pause } else { Icons::Play };
    let label = if playing {
        "Stop audition"
    } else {
        "Audition clip"
    };
    let key_path = Arc::clone(&path);
    div()
        .id(("search-audition", ix))
        .test_support()
        .role(Role::Button)
        .aria_label(label)
        .tab_index(0)
        .flex_shrink_0()
        .size_6()
        .rounded_full()
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .bg(if playing {
            theme.primary
        } else {
            theme.background.opacity(0.9)
        })
        .border_1()
        .border_color(if playing { theme.primary } else { theme.border })
        .tooltip(move |window, cx| Tooltip::new(label).build(window, cx))
        .on_mouse_down(MouseButton::Left, |_, window, cx| {
            cx.stop_propagation();
            window.prevent_default();
        })
        .on_click(cx.listener(move |this, _, _, cx| {
            cx.stop_propagation();
            this.toggle_audition(Arc::clone(&path), start_ms, cx);
        }))
        .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, _, cx| {
            if !ev.keystroke.modifiers.modified()
                && matches!(ev.keystroke.key.as_str(), "enter" | "space")
            {
                cx.stop_propagation();
                this.toggle_audition(Arc::clone(&key_path), start_ms, cx);
            }
        }))
        .child(Icon::new(icon).size_3().text_color(if playing {
            theme.primary_foreground
        } else {
            theme.foreground
        }))
}

fn matched_timestamp_label(hit: &Hit) -> Option<SharedString> {
    let span = hit.span?;
    if span.start_ms == 0 {
        return None;
    }
    Some(
        format!(
            "@ {}",
            crate::audio::format_duration_ms(span.start_ms, false)
        )
        .into(),
    )
}

fn timestamp_pill(ix: usize, text: SharedString, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    div()
        .id(("search-timestamp", ix))
        .test_support()
        .role(Role::Label)
        .aria_label(text.clone())
        .flex_shrink_0()
        .px_1p5()
        .py_0p5()
        .rounded_sm()
        .bg(theme.primary.opacity(0.18))
        .border_1()
        .border_color(theme.primary.opacity(0.35))
        .font_family(theme.mono_font_family.clone())
        .font_features(TABULAR_FIGURES.clone())
        .text_size(px(10.))
        .line_height(px(12.))
        .text_color(theme.primary)
        .child(text)
}

fn render_snippet_card(snip: &search::Snippet, cx: &App) -> AnyElement {
    let theme = cx.theme();
    v_flex()
        .absolute()
        .inset(CARD_INSET)
        .justify_between()
        .overflow_hidden()
        .child(
            div()
                .font_family(theme.mono_font_family.clone())
                .text_size(px(10.))
                .line_height(px(14.))
                .text_color(theme.foreground)
                .child(snip.text.clone()),
        )
        .child(
            div()
                .font_family(theme.mono_font_family.clone())
                .font_features(TABULAR_FIGURES.clone())
                .text_size(px(9.))
                .text_color(theme.muted_foreground)
                .child(format!("Line {}", snip.line)),
        )
        .into_any_element()
}

fn render_card_preview(
    ix: usize,
    hit: &Hit,
    ext: &str,
    look: Option<Look>,
    scrub_index: Option<usize>,
    size: gpui_kit::Size<Pixels>,
    cx: &Context<StageSearch>,
) -> Option<AnyElement> {
    let theme = cx.theme();
    if let Some(snip) = &hit.snippet
        && !hit.is_image()
        && !hit.is_audio()
        && !hit.is_video()
    {
        return Some(render_snippet_card(snip, cx));
    }
    let ts_badge = matched_timestamp_label(hit);
    let Some(look) = look else {
        return ts_badge.map(|ts| {
            div()
                .absolute()
                .inset_0()
                .child(
                    div()
                        .absolute()
                        .bottom_1p5()
                        .right_1p5()
                        .child(timestamp_pill(ix, ts, cx)),
                )
                .into_any_element()
        });
    };
    Some(match look {
        Look::Picture(image) => div()
            .absolute()
            .inset(CARD_INSET)
            .flex()
            .child(img(image).size_full().object_fit(ObjectFit::ScaleDown))
            .into_any_element(),
        Look::Audio {
            image,
            duration_ms,
            bpm,
            musical_key,
        } => render_audio_card_preview(ix, image, duration_ms, bpm, musical_key, ts_badge, cx),
        Look::Video {
            frames,
            duration_ms,
        } => render_video_card_preview(ix, &frames, duration_ms, scrub_index, ts_badge, cx),
        Look::Text(head) => div()
            .absolute()
            .top(CARD_INSET)
            .left(CARD_INSET)
            .right(CARD_INSET)
            .h(TEXT_LINE
                * ((size.height - CARD_INSET * 2.) / TEXT_LINE)
                    .floor()
                    .max(0.))
            .overflow_hidden()
            .font_family(theme.mono_font_family.clone())
            .text_size(TEXT_SIZE)
            .line_height(TEXT_LINE)
            .whitespace_nowrap()
            .text_color(theme.foreground)
            .child(head)
            .into_any_element(),
        Look::Icon => div()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .child(
                Icon::new(file_icon(ext))
                    .size_8()
                    .text_color(theme.muted_foreground),
            )
            .when_some(ts_badge, |card, ts| {
                card.child(
                    div()
                        .absolute()
                        .bottom_1p5()
                        .right_1p5()
                        .child(timestamp_pill(ix, ts, cx)),
                )
            })
            .into_any_element(),
    })
}

fn render_audio_card_preview(
    ix: usize,
    image: Arc<RenderImage>,
    duration_ms: u64,
    bpm: Option<u32>,
    musical_key: Option<String>,
    ts_badge: Option<SharedString>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let mut left_chips: Vec<SharedString> = Vec::new();
    if let Some(bpm) = bpm {
        left_chips.push(format!("{bpm} BPM").into());
    }
    if let Some(key) = musical_key {
        left_chips.push(key.into());
    }
    div()
        .absolute()
        .inset_0()
        .child(
            div()
                .absolute()
                .inset(CARD_INSET)
                .flex()
                .child(img(image).size_full().object_fit(ObjectFit::ScaleDown)),
        )
        .when(!left_chips.is_empty(), |card| {
            card.child(
                h_flex()
                    .absolute()
                    .bottom_1p5()
                    .left_1p5()
                    .gap_1()
                    .children(left_chips.into_iter().map(|chip| {
                        div()
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .bg(theme.background.opacity(0.84))
                            .font_family(theme.mono_font_family.clone())
                            .font_features(TABULAR_FIGURES.clone())
                            .text_size(px(10.))
                            .line_height(px(12.))
                            .text_color(theme.primary)
                            .child(chip)
                    })),
            )
        })
        .child(
            h_flex()
                .absolute()
                .bottom_1p5()
                .right_1p5()
                .gap_1()
                .when_some(ts_badge, |row, ts| row.child(timestamp_pill(ix, ts, cx)))
                .child(
                    div()
                        .px_1p5()
                        .py_0p5()
                        .rounded_sm()
                        .bg(theme.background.opacity(0.84))
                        .font_family(theme.mono_font_family.clone())
                        .text_size(px(10.))
                        .line_height(px(12.))
                        .font_features(TABULAR_FIGURES.clone())
                        .text_color(theme.foreground)
                        .child(crate::audio::format_duration_ms(
                            duration_ms,
                            duration_ms < 10_000,
                        )),
                ),
        )
        .into_any_element()
}

fn render_video_card_preview(
    ix: usize,
    frames: &[Arc<RenderImage>],
    duration_ms: u64,
    scrub_index: Option<usize>,
    ts_badge: Option<SharedString>,
    cx: &Context<StageSearch>,
) -> AnyElement {
    let theme = cx.theme();
    let count = frames.len().max(1);
    let active_idx = scrub_index.unwrap_or(0).min(count - 1);
    let image = frames.get(active_idx).cloned();
    let bounds_cell = Rc::new(Cell::new(Bounds::default()));
    let bounds_paint = Rc::clone(&bounds_cell);
    let scrub_bar = scrub_index.filter(|_| count > 1).map(|idx| {
        #[expect(clippy::cast_precision_loss, reason = "scrub bar progress ratio")]
        let pct = ((idx + 1) as f32 / count as f32).clamp(0.0, 1.0);
        div()
            .absolute()
            .bottom_0()
            .left_0()
            .right_0()
            .h(px(2.5))
            .bg(theme.background.opacity(0.45))
            .child(div().h_full().w(gpui_kit::relative(pct)).bg(theme.primary))
    });

    div()
        .absolute()
        .inset_0()
        .bg(crate::theme::video_backdrop())
        .when_some(image, |card, frame| {
            card.child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .child(img(frame).size_full().object_fit(ObjectFit::Contain)),
            )
        })
        .child(
            canvas(
                move |bounds, _, _| bounds_paint.set(bounds),
                |_, (), _, _| {},
            )
            .absolute()
            .inset_0(),
        )
        .on_mouse_move(cx.listener(move |this, ev: &MouseMoveEvent, _, cx| {
            if count <= 1 {
                return;
            }
            let bounds = bounds_cell.get();
            let w: f32 = bounds.size.width.into();
            if w <= 1.0 {
                return;
            }
            let ox: f32 = bounds.origin.x.into();
            let mx: f32 = ev.position.x.into();
            let frac = ((mx - ox) / w).clamp(0.0, 0.9999);
            #[expect(
                clippy::cast_precision_loss,
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "clamped fraction maps into 0..count frame index"
            )]
            let frame_idx = (frac * count as f32).floor() as usize;
            this.scrub_video(ix, frame_idx.min(count - 1), cx);
        }))
        .child(
            div()
                .absolute()
                .bottom_1p5()
                .left_1p5()
                .px_1()
                .py_0p5()
                .rounded_sm()
                .bg(theme.background.opacity(0.84))
                .child(Icon::new(Icons::Film).size_3().text_color(theme.foreground)),
        )
        .child(
            h_flex()
                .absolute()
                .bottom_1p5()
                .right_1p5()
                .gap_1()
                .when_some(ts_badge, |row, ts| row.child(timestamp_pill(ix, ts, cx)))
                .child(
                    div()
                        .px_1p5()
                        .py_0p5()
                        .rounded_sm()
                        .bg(theme.background.opacity(0.84))
                        .font_family(theme.mono_font_family.clone())
                        .text_size(px(10.))
                        .line_height(px(12.))
                        .font_features(TABULAR_FIGURES.clone())
                        .text_color(theme.foreground)
                        .child(crate::audio::format_duration_ms(duration_ms, false)),
                ),
        )
        .children(scrub_bar)
        .into_any_element()
}

fn search_hit_drag(
    state: &gpui_kit::Entity<crate::state::AppState>,
    path: &Path,
    node: Option<HeldNode>,
) -> Option<crate::drag::DraggedItems> {
    path.is_absolute()
        .then(|| crate::drag::DraggedItems::for_search_hit(state.clone(), path.to_path_buf(), node))
}

fn render_hit_checkbox(
    id: (&'static str, usize),
    name: &str,
    check: Check,
    show: bool,
    state: gpui_kit::Entity<crate::state::AppState>,
    node: HeldNode,
    cx: &App,
) -> impl IntoElement {
    let theme = cx.theme();
    let cb_state = match check {
        Check::Off => CheckboxState::Unchecked,
        Check::Mixed => CheckboxState::Indeterminate,
        Check::On => CheckboxState::Checked,
    };
    let mark = match cb_state {
        CheckboxState::Checked => Some(IconName::Check),
        CheckboxState::Indeterminate => Some(IconName::Minus),
        CheckboxState::Unchecked => None,
    };
    let border = if check == Check::Off {
        theme.muted_foreground.opacity(0.55)
    } else {
        theme.primary
    };
    Checkbox::new(id)
        .state(cb_state)
        .tab_stop(false)
        .accessibility_label(format!("Select {name}"))
        .on_change(move |_, _, _, cx| {
            cx.stop_propagation();
            state.update(cx, |s, cx| s.toggle_check(node, cx));
        })
        .on_mouse_down(MouseButton::Left, |_, window, cx| {
            cx.stop_propagation();
            window.prevent_default();
        })
        .flex_shrink_0()
        .child(
            CheckboxIndicator::new()
                .state(cb_state)
                .size_4()
                .flex()
                .items_center()
                .justify_center()
                .rounded_sm()
                .border_1()
                .border_color(border)
                .bg(theme.background.opacity(0.92))
                .when(!show, |indicator| indicator.opacity(0.))
                .styles(|styles| {
                    styles
                        .checked(|style| style.bg(theme.primary).border_color(theme.primary))
                        .indeterminate(|style| style.bg(theme.primary).border_color(theme.primary))
                })
                .when_some(mark, |indicator, mark| {
                    indicator.child(
                        Icon::new(mark)
                            .size_3()
                            .text_color(theme.primary_foreground),
                    )
                }),
        )
}

fn provenance_label(hit: &Hit) -> Option<SharedString> {
    let mut parts: Vec<String> = Vec::with_capacity(3);
    if hit.provenance.filename {
        parts.push("Name".to_owned());
    }
    if hit.provenance.lexical {
        parts.push(if hit.is_audio() { "Tags" } else { "Text" }.to_owned());
    }
    if hit.provenance.semantic {
        let kind = match hit.kind {
            MediaKind::Image => "Visual",
            MediaKind::Audio => "Audio",
            MediaKind::Video => "Video",
            MediaKind::Text => "Semantic",
        };
        if let Some(pct) = hit.provenance.score_pct {
            parts.push(format!("{kind} {pct}%"));
        } else {
            parts.push(kind.to_owned());
        }
    }
    (!parts.is_empty()).then(|| parts.join(" · ").into())
}

fn provenance_pill(text: SharedString, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    div()
        .flex_shrink_0()
        .px_1p5()
        .py_0p5()
        .rounded_sm()
        .bg(theme
            .background
            .opacity(if theme.is_dark() { 0.82 } else { 0.9 }))
        .border_1()
        .border_color(theme.border)
        .font_features(TABULAR_FIGURES.clone())
        .text_size(px(10.))
        .line_height(px(12.))
        .text_color(theme.muted_foreground)
        .child(text)
}

fn render_search_stack_badge(
    stack_id: usize,
    count: usize,
    expanded: bool,
    cx: &Context<StageSearch>,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let label: SharedString = if expanded {
        format!("− ×{count}").into()
    } else {
        format!("×{count}").into()
    };
    let aria: SharedString = if expanded {
        format!("Collapse stack of {count} items").into()
    } else {
        format!("Expand stack of {count} similar items").into()
    };
    let tip = aria.clone();
    h_flex()
        .id(("search-stack-badge", stack_id))
        .test_support()
        .role(Role::Button)
        .aria_label(aria)
        .aria_expanded(expanded)
        .tab_index(0)
        .flex_shrink_0()
        .px_1p5()
        .py_0p5()
        .gap_1()
        .items_center()
        .rounded_full()
        .bg(if expanded {
            theme.primary
        } else {
            theme.background.opacity(0.92)
        })
        .border_1()
        .border_color(theme.primary.opacity(0.65))
        .cursor_pointer()
        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(move |this, _, _, cx| {
            cx.stop_propagation();
            this.groups.toggle_stack(stack_id);
            cx.notify();
        }))
        .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, _, cx| {
            if !ev.keystroke.modifiers.modified()
                && matches!(ev.keystroke.key.as_str(), "enter" | "space")
            {
                cx.stop_propagation();
                this.groups.toggle_stack(stack_id);
                cx.notify();
            }
        }))
        .child(Icon::new(Icons::Layers).size_3().text_color(if expanded {
            theme.primary_foreground
        } else {
            theme.primary
        }))
        .child(
            div()
                .font_family(theme.mono_font_family.clone())
                .font_features(TABULAR_FIGURES.clone())
                .text_size(px(10.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(if expanded {
                    theme.primary_foreground
                } else {
                    theme.primary
                })
                .child(label),
        )
}

fn scope_label(scope: &SearchScope) -> String {
    match scope {
        SearchScope::AllFolders => "All Folders".into(),
        SearchScope::Folder(path) => folder_name(path),
    }
}

fn folder_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

fn file_name(path: &Path) -> SharedString {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
        .into()
}

fn file_ext(path: &Path) -> String {
    path.extension()
        .and_then(|s| s.to_str())
        .map_or_default(str::to_lowercase)
}

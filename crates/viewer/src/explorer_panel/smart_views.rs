//! Quiet collapsible **Smart Views** and **Concepts** sections, each rendered
//! in the Explorer sidebar only while it holds something: a pinned search
//! (`STR-69`) or a trained concept (`STR-106`).

use gpui_kit::assets::IconName as Icons;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenuItem};
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, AppContext as _, Context, Entity, FontWeight, IntoElement, KeyDownEvent,
    MouseButton, ParentElement as _, Role, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, TestSupportExt as _, Window, div, prelude::*, px,
};

use super::ExplorerPanel;
use crate::persist::{SavedConcept, SavedSmartView};
use crate::theme::TABULAR_FIGURES;

struct RenameSession {
    id: String,
    input: Entity<InputState>,
    _sub: Subscription,
}

#[derive(Default)]
pub(super) struct SmartViewsUi {
    collapsed: bool,
    rename: Option<RenameSession>,
    concepts_collapsed: bool,
    concept_rename: Option<RenameSession>,
    confirm_delete_concept: Option<String>,
}

impl ExplorerPanel {
    pub(super) fn render_smart_views(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let views = self.state.read(cx).smart_views().to_vec();
        if views.is_empty() {
            return None;
        }
        let theme = cx.theme();
        let collapsed = self.smart_views.collapsed;
        let count_text: SharedString = format!("{}", views.len()).into();

        let header = h_flex()
            .id("smart-views-toggle")
            .test_support()
            .role(Role::Button)
            .aria_label("Smart Views")
            .aria_expanded(!collapsed)
            .w_full()
            .h_7()
            .px_2()
            .gap_1p5()
            .items_center()
            .justify_between()
            .cursor_pointer()
            .hover(|s| s.bg(theme.sidebar_accent.opacity(0.6)))
            .on_click(cx.listener(|this, _, _, cx| {
                this.smart_views.collapsed = !this.smart_views.collapsed;
                cx.notify();
            }))
            .child(
                h_flex()
                    .min_w_0()
                    .items_center()
                    .gap_1()
                    .child(
                        Icon::new(if collapsed {
                            Icons::ChevronRight
                        } else {
                            Icons::ChevronDown
                        })
                        .size_3()
                        .text_color(theme.muted_foreground),
                    )
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.muted_foreground)
                            .child("Smart Views"),
                    ),
            )
            .child(
                div()
                    .px_1p5()
                    .py_0p5()
                    .rounded_full()
                    .bg(theme.muted)
                    .font_features(TABULAR_FIGURES.clone())
                    .text_size(px(10.))
                    .text_color(theme.muted_foreground)
                    .child(count_text),
            );

        let rows = (!collapsed).then(|| {
            v_flex()
                .id("smart-view-rows")
                .test_support()
                .role(Role::List)
                .w_full()
                .min_h_0()
                .overflow_y_scroll()
                .pb_1()
                .children(
                    views
                        .iter()
                        .enumerate()
                        .map(|(ix, view)| self.render_smart_view_row(ix, view, cx)),
                )
        });

        Some(
            v_flex()
                .id("sidebar-smart-views")
                .test_support()
                .role(Role::Region)
                .aria_label("Smart Views")
                .flex_shrink_0()
                .w_full()
                .max_h(px(184.))
                .border_t_1()
                .border_color(theme.sidebar_border)
                .child(header)
                .children(rows)
                .into_any_element(),
        )
    }

    fn render_smart_view_row(
        &self,
        ix: usize,
        view: &SavedSmartView,
        cx: &Context<Self>,
    ) -> AnyElement {
        if let Some(rename) = self.smart_views.rename.as_ref().filter(|r| r.id == view.id) {
            return render_smart_view_rename_row(ix, &rename.input, cx);
        }

        let theme = cx.theme();
        let open_id = view.id.clone();
        let unpin_id = view.id.clone();
        let menu_open_id = view.id.clone();
        let menu_rename_id = view.id.clone();
        let menu_rename_name = view.name.clone();
        let menu_unpin_id = view.id.clone();
        let entity = cx.entity();
        let state_entity = self.state.clone();
        let label: SharedString = view.name.clone().into();
        let icon = if view.seeds.is_empty() {
            Icons::Sparkles
        } else {
            Icons::Pin
        };

        h_flex()
            .id(("smart-view", ix))
            .test_support()
            .role(Role::ListItem)
            .aria_label(label.clone())
            .w_full()
            .h_7()
            .flex_shrink_0()
            .px_2()
            .gap_1p5()
            .items_center()
            .cursor_pointer()
            .hover(|s| s.bg(theme.sidebar_accent))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.state
                    .update(cx, |s, cx| s.open_smart_view(&open_id, cx));
            }))
            .context_menu(move |menu, _, _| {
                let open_state = state_entity.clone();
                let unpin_state = state_entity.clone();
                let rename_panel = entity.clone();
                let open_id = menu_open_id.clone();
                let rename_id = menu_rename_id.clone();
                let rename_name = menu_rename_name.clone();
                let unpin_id = menu_unpin_id.clone();
                menu.item(PopupMenuItem::new("Open").on_click(move |_, _, cx| {
                    open_state.update(cx, |s, cx| s.open_smart_view(&open_id, cx));
                }))
                .item(
                    PopupMenuItem::new("Rename…").on_click(move |_, window, cx| {
                        rename_panel.update(cx, |this, cx| {
                            this.begin_smart_view_rename(
                                rename_id.clone(),
                                rename_name.clone(),
                                window,
                                cx,
                            );
                        });
                    }),
                )
                .separator()
                .item(PopupMenuItem::new("Unpin").on_click(move |_, _, cx| {
                    unpin_state.update(cx, |s, cx| s.unpin_smart_view(&unpin_id, cx));
                }))
            })
            .child(Icon::new(icon).size_3p5().text_color(theme.primary))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .text_color(theme.sidebar_foreground)
                    .child(label),
            )
            .child(
                Button::new(("smart-view-unpin", ix))
                    .xsmall()
                    .compact()
                    .ghost()
                    .icon(IconName::Close)
                    .tooltip("Unpin Smart View")
                    .accessibility_label("Unpin Smart View")
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.state
                            .update(cx, |s, cx| s.unpin_smart_view(&unpin_id, cx));
                    })),
            )
            .into_any_element()
    }

    pub(super) fn begin_smart_view_rename(
        &mut self,
        id: String,
        current_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = cx.new(|cx| {
            let mut state = InputState::new(window, cx).default_value(current_name);
            state.focus(window, cx);
            state.select_all(window, cx);
            state
        });
        let sub = cx.subscribe(&input, |this, _, event: &InputEvent, cx| match event {
            InputEvent::PressEnter { .. } | InputEvent::Blur => {
                this.commit_smart_view_rename(cx);
            }
            _ => {}
        });
        self.smart_views.rename = Some(RenameSession {
            id,
            input,
            _sub: sub,
        });
        cx.notify();
    }

    fn commit_smart_view_rename(&mut self, cx: &mut Context<Self>) {
        let Some(rename) = self.smart_views.rename.take() else {
            return;
        };
        let next = rename.input.read(cx).value().to_string();
        self.state
            .update(cx, |s, cx| s.rename_smart_view(&rename.id, &next, cx));
        cx.notify();
    }

    fn cancel_smart_view_rename(&mut self, cx: &mut Context<Self>) {
        self.smart_views.rename = None;
        cx.notify();
    }

    pub(super) fn render_concepts(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let concepts = self.state.read(cx).concepts().to_vec();
        if concepts.is_empty() {
            return None;
        }
        let theme = cx.theme();
        let collapsed = self.smart_views.concepts_collapsed;
        let count_text: SharedString = format!("{}", concepts.len()).into();

        let header = h_flex()
            .id("concepts-toggle")
            .test_support()
            .role(Role::Button)
            .aria_label("Concepts")
            .aria_expanded(!collapsed)
            .w_full()
            .h_7()
            .px_2()
            .gap_1p5()
            .items_center()
            .justify_between()
            .cursor_pointer()
            .hover(|s| s.bg(theme.sidebar_accent.opacity(0.6)))
            .on_click(cx.listener(|this, _, _, cx| {
                this.smart_views.concepts_collapsed = !this.smart_views.concepts_collapsed;
                cx.notify();
            }))
            .child(
                h_flex()
                    .min_w_0()
                    .items_center()
                    .gap_1()
                    .child(
                        Icon::new(if collapsed {
                            Icons::ChevronRight
                        } else {
                            Icons::ChevronDown
                        })
                        .size_3()
                        .text_color(theme.muted_foreground),
                    )
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.muted_foreground)
                            .child("Concepts"),
                    ),
            )
            .child(
                div()
                    .px_1p5()
                    .py_0p5()
                    .rounded_full()
                    .bg(theme.muted)
                    .font_features(TABULAR_FIGURES.clone())
                    .text_size(px(10.))
                    .text_color(theme.muted_foreground)
                    .child(count_text),
            );

        let rows = (!collapsed).then(|| {
            v_flex()
                .id("concept-rows")
                .test_support()
                .role(Role::List)
                .w_full()
                .min_h_0()
                .overflow_y_scroll()
                .pb_1()
                .children(
                    concepts
                        .iter()
                        .enumerate()
                        .map(|(ix, concept)| self.render_concept_row(ix, concept, cx)),
                )
        });

        Some(
            v_flex()
                .id("sidebar-concepts")
                .test_support()
                .role(Role::Region)
                .aria_label("Concepts")
                .flex_shrink_0()
                .w_full()
                .max_h(px(184.))
                .border_t_1()
                .border_color(theme.sidebar_border)
                .child(header)
                .children(rows)
                .into_any_element(),
        )
    }

    fn render_concept_row(
        &self,
        ix: usize,
        concept: &SavedConcept,
        cx: &Context<Self>,
    ) -> AnyElement {
        if let Some(rename) = self
            .smart_views
            .concept_rename
            .as_ref()
            .filter(|r| r.id == concept.id)
        {
            return render_concept_rename_row(ix, &rename.input, cx);
        }

        let theme = cx.theme();
        let confirming =
            self.smart_views.confirm_delete_concept.as_deref() == Some(concept.id.as_str());
        let open_id = concept.id.clone();
        let delete_id = concept.id.clone();
        let confirm_id = concept.id.clone();
        let menu_id = concept.id.clone();
        let menu_name = concept.name.clone();
        let entity = cx.entity();
        let state_entity = self.state.clone();
        let label: SharedString = concept.name.clone().into();
        let counts: SharedString = if concept.negatives.is_empty() {
            format!("+{}", concept.positives.len()).into()
        } else {
            format!("+{} −{}", concept.positives.len(), concept.negatives.len()).into()
        };

        h_flex()
            .id(("concept-row", ix))
            .test_support()
            .role(Role::ListItem)
            .aria_label(label.clone())
            .w_full()
            .h_7()
            .flex_shrink_0()
            .px_2()
            .gap_1p5()
            .items_center()
            .cursor_pointer()
            .hover(|s| s.bg(theme.sidebar_accent))
            .when(confirming, |row| {
                row.capture_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape" {
                        this.smart_views.confirm_delete_concept = None;
                        cx.stop_propagation();
                        cx.notify();
                    }
                }))
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                this.smart_views.confirm_delete_concept = None;
                this.state.update(cx, |s, cx| s.open_concept(&open_id, cx));
            }))
            .context_menu(move |menu, _, _| {
                concept_context_menu(menu, &state_entity, &entity, &menu_id, &menu_name)
            })
            .child(
                Icon::new(Icons::BrainCircuit)
                    .size_3p5()
                    .text_color(theme.primary),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .text_color(theme.sidebar_foreground)
                    .child(label),
            )
            .child(Self::render_concept_row_actions(
                ix, confirming, counts, delete_id, confirm_id, cx,
            ))
            .into_any_element()
    }

    fn render_concept_row_actions(
        ix: usize,
        confirming: bool,
        counts: SharedString,
        delete_id: String,
        confirm_id: String,
        cx: &Context<Self>,
    ) -> AnyElement {
        if confirming {
            return h_flex()
                .items_center()
                .gap_1()
                .child(
                    Button::new(("concept-confirm-delete", ix))
                        .xsmall()
                        .danger()
                        .label("Delete")
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.smart_views.confirm_delete_concept = None;
                            this.state
                                .update(cx, |s, cx| s.delete_concept(&confirm_id, cx));
                        })),
                )
                .child(
                    Button::new(("concept-cancel-delete", ix))
                        .xsmall()
                        .ghost()
                        .label("Cancel")
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.smart_views.confirm_delete_concept = None;
                            cx.notify();
                        })),
                )
                .into_any_element();
        }
        let muted = cx.theme().muted_foreground;
        h_flex()
            .items_center()
            .gap_1p5()
            .child(
                div()
                    .font_features(TABULAR_FIGURES.clone())
                    .text_size(px(10.))
                    .text_color(muted)
                    .child(counts),
            )
            .child(
                Button::new(("concept-delete", ix))
                    .xsmall()
                    .compact()
                    .ghost()
                    .icon(IconName::Close)
                    .tooltip("Delete Concept")
                    .accessibility_label("Delete Concept")
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.smart_views.confirm_delete_concept = Some(delete_id.clone());
                        cx.notify();
                    })),
            )
            .into_any_element()
    }

    pub(super) fn begin_concept_rename(
        &mut self,
        id: String,
        current_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = cx.new(|cx| {
            let mut state = InputState::new(window, cx).default_value(current_name);
            state.focus(window, cx);
            state.select_all(window, cx);
            state
        });
        let sub = cx.subscribe(&input, |this, _, event: &InputEvent, cx| match event {
            InputEvent::PressEnter { .. } | InputEvent::Blur => {
                this.commit_concept_rename(cx);
            }
            _ => {}
        });
        self.smart_views.concept_rename = Some(RenameSession {
            id,
            input,
            _sub: sub,
        });
        cx.notify();
    }

    fn commit_concept_rename(&mut self, cx: &mut Context<Self>) {
        let Some(rename) = self.smart_views.concept_rename.take() else {
            return;
        };
        let next = rename.input.read(cx).value().to_string();
        self.state
            .update(cx, |s, cx| s.rename_concept(&rename.id, &next, cx));
        cx.notify();
    }

    fn cancel_concept_rename(&mut self, cx: &mut Context<Self>) {
        self.smart_views.concept_rename = None;
        cx.notify();
    }
}

fn concept_context_menu(
    menu: gpui_kit::component::menu::PopupMenu,
    state: &Entity<crate::state::AppState>,
    panel: &Entity<ExplorerPanel>,
    id: &str,
    name: &str,
) -> gpui_kit::component::menu::PopupMenu {
    let open_state = state.clone();
    let delete_panel = panel.clone();
    let rename_panel = panel.clone();
    let open_id = id.to_owned();
    let rename_id = id.to_owned();
    let rename_name = name.to_owned();
    let delete_id = id.to_owned();
    menu.item(PopupMenuItem::new("Open").on_click(move |_, _, cx| {
        open_state.update(cx, |s, cx| s.open_concept(&open_id, cx));
    }))
    .item(
        PopupMenuItem::new("Rename…").on_click(move |_, window, cx| {
            rename_panel.update(cx, |this, cx| {
                this.begin_concept_rename(rename_id.clone(), rename_name.clone(), window, cx);
            });
        }),
    )
    .separator()
    .item(PopupMenuItem::new("Delete…").on_click(move |_, _, cx| {
        delete_panel.update(cx, |this, cx| {
            this.smart_views.confirm_delete_concept = Some(delete_id.clone());
            cx.notify();
        });
    }))
}

fn render_concept_rename_row(
    ix: usize,
    input: &Entity<InputState>,
    cx: &Context<ExplorerPanel>,
) -> AnyElement {
    h_flex()
        .id(("concept-rename-row", ix))
        .test_support()
        .w_full()
        .flex_shrink_0()
        .px_2()
        .py_0p5()
        .items_center()
        .gap_1()
        .capture_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
            if event.keystroke.key == "escape" {
                this.cancel_concept_rename(cx);
                cx.stop_propagation();
            }
        }))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(Input::new(input).id("concept-rename-input").xsmall()),
        )
        .into_any_element()
}

fn render_smart_view_rename_row(
    ix: usize,
    input: &Entity<InputState>,
    cx: &Context<ExplorerPanel>,
) -> AnyElement {
    h_flex()
        .id(("smart-view-rename-row", ix))
        .test_support()
        .w_full()
        .flex_shrink_0()
        .px_2()
        .py_0p5()
        .items_center()
        .gap_1()
        .capture_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
            if event.keystroke.key == "escape" {
                this.cancel_smart_view_rename(cx);
                cx.stop_propagation();
            }
        }))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(Input::new(input).id("smart-view-rename-input").xsmall()),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AppContext as _, ElementId, ScrollDelta, TestAppContext, point, px};

    use crate::{AppView, SAVE_DELAY, Session, StageView, StateStore};

    fn open_smart_view_workspace(
        cx: &mut TestAppContext,
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        std::path::PathBuf,
        gpui_kit::AnyWindowHandle,
        gpui_kit::Entity<AppView>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let state_dir = tempfile::tempdir().unwrap();
        let state_path = state_dir.path().join("state.json");
        std::fs::write(root.join("warm_sunset.txt"), "golden sunset over ocean\n").unwrap();
        std::fs::write(root.join("cold_rain.txt"), "cold grey rain\n").unwrap();
        let session = Session {
            store: Some(StateStore::at(&state_path)),
            ..Session::default()
        };
        let (handle, view) = crate::testing::open_app(cx, root, session);
        (dir, state_dir, state_path, handle, view)
    }

    #[gpui_kit::test]
    fn many_smart_views_scroll_inside_the_sidebar(cx: &mut TestAppContext) {
        let (_dir, _state_dir, _state_path, handle, view) = open_smart_view_workspace(cx);
        let state = cx.read_entity(&view, |v, _| v.state().clone());
        state.update(cx, |state, cx| {
            for n in 0..12 {
                let view = crate::SavedSmartView {
                    query: format!("view {n}"),
                    ..crate::SavedSmartView::default()
                };
                state.pin_smart_view(view, cx);
            }
        });
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            let (section, rows) = (
                w.find("sidebar-smart-views").bounds(),
                w.find("smart-view-rows").bounds(),
            );
            assert!(rows.bottom() <= section.bottom());
            assert_eq!(w.find("smart-views-toggle").expanded(), Some(true));
            let first = w.find(("smart-view", 0usize)).bounds();
            assert_eq!(first.size.height, px(28.), "rows scroll, not shrink");
            let last = ("smart-view", 11usize);
            assert!(!w.find(last).visible());
            w.scroll(
                "smart-view-rows",
                ScrollDelta::Pixels(point(px(0.), px(-2000.))),
                cx,
            );
            w.render_frame(cx);
            let row = w.find(last);
            assert!(row.visible() && row.bounds().bottom() <= section.bottom());
            w.click("smart-views-toggle", cx);
            w.render_frame(cx);
            assert_eq!(w.find("smart-views-toggle").expanded(), Some(false));
        })
        .unwrap();
    }

    /// Opens a rename, types a name and presses Enter or Esc, twice over. The
    /// rename's input held keyboard focus and is gone: the window's commands
    /// reach the app all the same.
    fn rename_twice(
        cx: &mut TestAppContext,
        handle: gpui_kit::AnyWindowHandle,
        (row, input): (&'static str, &'static str),
        rename: impl Fn(&mut gpui_kit::Window, &mut gpui_kit::App),
    ) {
        for (typed, key) in [("Golden Hour", "enter"), ("Dusk", "escape")] {
            cx.update_window(handle, |_, w, cx| {
                rename(w, cx);
                w.render_frame(cx);
                assert!(w.find(input).visible());
                w.input(typed, cx);
                w.press(key, cx);
            })
            .unwrap();
            cx.run_until_parked();
            cx.update_window(handle, |_, w, cx| {
                w.render_frame(cx);
                assert!(w.try_find(input).is_none(), "{key} ends it");
                assert_eq!(w.find((row, 0usize)).label(), Some("Golden Hour"), "{key}");
                assert!(
                    w.is_action_available(&crate::keys::FocusFilter, cx),
                    "{key}"
                );
            })
            .unwrap();
        }
    }

    #[gpui_kit::test]
    fn enter_saves_a_new_name_and_escape_keeps_the_old_one(cx: &mut TestAppContext) {
        let (_dir, _state_dir, _state_path, handle, view) = open_smart_view_workspace(cx);
        let (explorer, state) =
            cx.read_entity(&view, |v, _| (v.explorer().clone(), v.state().clone()));
        let (pinned, concept) = state.update(cx, |state, cx| {
            let view = crate::SavedSmartView {
                query: "sunset".into(),
                ..crate::SavedSmartView::default()
            };
            state.pin_smart_view(view, cx);
            let concept = crate::SavedConcept {
                name: "warm".into(),
                positives: vec!["warm_sunset.txt".into()],
                ..crate::SavedConcept::default()
            };
            let concept = state.save_concept(concept, cx).unwrap();
            (state.smart_views()[0].id.clone(), concept)
        });
        rename_twice(
            cx,
            handle,
            ("smart-view", "smart-view-rename-input"),
            |w, cx| {
                explorer.update(cx, |panel, cx| {
                    panel.begin_smart_view_rename(pinned.clone(), "sunset".into(), w, cx);
                });
            },
        );
        rename_twice(
            cx,
            handle,
            ("concept-row", "concept-rename-input"),
            |w, cx| {
                explorer.update(cx, |panel, cx| {
                    panel.begin_concept_rename(concept.clone(), "warm".into(), w, cx);
                });
            },
        );
    }

    #[gpui_kit::test]
    fn pin_open_rename_persist_and_unpin_smart_views(cx: &mut TestAppContext) {
        let (_dir, _state_dir, state_path, handle, view) = open_smart_view_workspace(cx);

        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.try_find("sidebar-smart-views").is_none());
            w.click("title-search", cx);
        })
        .unwrap();
        cx.run_until_parked();

        let search_entity = cx.read_entity(&view, |v, cx| v.stage().read(cx).search().clone());
        cx.update_window(handle, |_, w, cx| {
            search_entity.update(cx, |s, cx| {
                s.set_query_for_test("sunset", w, cx);
            });
            w.render_frame(cx);
            w.within("search-kind").click(ElementId::from(4usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.find("search-pin-view").visible());
            w.click("search-pin-view", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.find("sidebar-smart-views").visible());
            assert_eq!(w.find(("smart-view", 0usize)).label(), Some("sunset"));
        })
        .unwrap();

        cx.executor().advance_clock(SAVE_DELAY);
        cx.run_until_parked();
        let saved = StateStore::at(&state_path).load().expect("state saved");
        assert_eq!(saved.smart_views.len(), 1);
        assert_eq!(saved.smart_views[0].query, "sunset");
        assert_eq!(saved.smart_views[0].kind, explorer::KindFilter::Text);

        cx.update_window(handle, |_, w, cx| {
            w.click("search-clear", cx);
            w.click("search-close", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.click(("smart-view", 0usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            cx.read_entity(&view, |v, cx| v.state().read(cx).stage_view()),
            StageView::Search
        );
        assert_eq!(
            cx.read_entity(
                &search_entity,
                crate::stage::search::StageSearch::query_text_for_test
            ),
            "sunset"
        );

        let id = cx.read_entity(&view, |v, cx| {
            v.state().read(cx).smart_views()[0].id.clone()
        });
        let state_entity = cx.read_entity(&view, |v, _| v.state().clone());
        cx.update_window(handle, |_, _, cx| {
            state_entity.update(cx, |s, cx| {
                s.rename_smart_view(&id, "Golden Hour", cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert_eq!(w.find(("smart-view", 0usize)).label(), Some("Golden Hour"));
            w.click(("smart-view-unpin", 0usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.try_find("sidebar-smart-views").is_none());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn train_persist_refine_open_and_delete_personal_concepts(cx: &mut TestAppContext) {
        let mut v_pos_a = vec![0.0_f32; crate::search::backend::WIDTH];
        let mut v_pos_b = vec![0.0_f32; crate::search::backend::WIDTH];
        let mut v_cand = vec![0.0_f32; crate::search::backend::WIDTH];
        let mut v_neg = vec![0.0_f32; crate::search::backend::WIDTH];
        v_pos_a[0] = 1.0;
        v_pos_b[0] = 0.96;
        v_pos_b[1] = 0.28;
        v_cand[0] = 0.92;
        v_cand[2] = 0.39;
        v_neg[3] = 1.0;

        let indexed = crate::testing::Indexed::new(&[
            ("pos_a.txt", v_pos_a),
            ("pos_b.txt", v_pos_b),
            ("cand.txt", v_cand),
            ("neg.txt", v_neg),
        ]);
        let state_dir = tempfile::tempdir().unwrap();
        let state_path = state_dir.path().join("state.json");
        let session = Session {
            store: Some(StateStore::at(&state_path)),
            search_dir: Some(indexed.store.path().to_path_buf()),
            ..Session::default()
        };
        let (handle, view) = crate::testing::open_app(cx, indexed.root.clone(), session);
        let state_entity = cx.read_entity(&view, |v, _| v.state().clone());

        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.try_find("sidebar-concepts").is_none());
            state_entity.update(cx, |s, cx| {
                s.find_similar(indexed.root.join("pos_a.txt"), cx);
            });
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.click("search-save-concept", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.try_find("sidebar-concepts").is_some());
            assert!(w.try_find("search-concept-chip").is_some());
            assert_eq!(w.find(("concept-row", 0usize)).label(), Some("pos_a"));
        })
        .unwrap();

        cx.executor().advance_clock(SAVE_DELAY);
        cx.run_until_parked();
        let saved = StateStore::at(&state_path).load().expect("state saved");
        assert_eq!(saved.concepts.len(), 1);
        assert_eq!(
            saved.concepts[0].weights.len(),
            crate::search::backend::WIDTH
        );

        let id = saved.concepts[0].id.clone();
        cx.update_window(handle, |_, _, cx| {
            state_entity.update(cx, |s, cx| {
                s.rename_concept(&id, "Heroic", cx);
            });
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert_eq!(w.find(("concept-row", 0usize)).label(), Some("Heroic"));
            w.click("search-concept-clear", cx);
            w.click("search-close", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.click(("concept-row", 0usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            cx.read_entity(&view, |v, cx| v.state().read(cx).stage_view()),
            StageView::Search
        );
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.try_find("search-concept-chip").is_some());
            for (btn, visible) in [
                ("concept-delete", true),
                ("concept-cancel-delete", false),
                ("concept-delete", true),
                ("concept-confirm-delete", false),
            ] {
                w.click((btn, 0usize), cx);
                w.render_frame(cx);
                assert_eq!(
                    w.try_find(("concept-confirm-delete", 0usize)).is_some(),
                    visible
                );
            }
            assert!(w.try_find("sidebar-concepts").is_none());
        })
        .unwrap();
    }
}

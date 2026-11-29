//! Folder scope, result ordering and the nonblocking index-issue disclosure.
use super::{ExplorerPanel, Notice, Order, Phase};
use gpui_kit::assets::IconName as Icons;
use gpui_kit::component::button::{Button, ButtonGroup, ButtonVariants as _};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Selectable as _, Sizable as _, h_flex, v_flex,
};
use gpui_kit::{
    AnyElement, Context, IntoElement, ParentElement as _, Styled as _, div, prelude::*,
};
use std::path::Path;

fn folder_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

impl ExplorerPanel {
    pub(in crate::explorer_panel) fn scope_control(&self, cx: &Context<Self>) -> AnyElement {
        let Some(scope) = self.search_folder(cx) else {
            return div().child("Choose a folder").into_any_element();
        };
        let full = scope.display().to_string();
        let panel = cx.weak_entity();
        let switch = Button::new("content-folder")
            .small()
            .ghost()
            .icon(Icons::Folder)
            .child(div().min_w_0().truncate().child(folder_name(&scope)))
            .child(Icon::new(IconName::ChevronDown).size_3())
            .accessibility_label(full.clone())
            .tooltip(full)
            .max_w_full()
            .overflow_hidden()
            .dropdown_menu(move |mut menu, _, cx| {
                let Some(entity) = panel.upgrade() else {
                    return menu;
                };
                let this = entity.read(cx);
                let mut choices = vec![scope.clone()];
                if let Some(browsing) = this.browsing_folder(cx) {
                    choices.push(browsing);
                }
                if let Some(explorer) = this.state.read(cx).explorer() {
                    let tree = explorer.tree();
                    if let Some(mut id) = tree.find_abs(&scope) {
                        while let Some(parent) = tree.parent(id) {
                            if tree.folder_of(parent).is_none() {
                                break;
                            }
                            choices.push(tree.abs_path(parent));
                            id = parent;
                        }
                    }
                    choices.extend(
                        tree.folders()
                            .filter(|id| tree.kind(*id).is_folder())
                            .map(|id| tree.abs_path(id)),
                    );
                }
                let mut added = std::collections::HashSet::new();
                for path in choices {
                    if !added.insert(path.clone()) {
                        continue;
                    }
                    let panel = panel.clone();
                    menu = menu.item(
                        PopupMenuItem::new(path.display().to_string())
                            .checked(path == scope)
                            .on_click(move |_, window, cx| {
                                let _alive = panel.update(cx, |this, cx| {
                                    this.choose_search_folder(&path, cx);
                                    this.focus_filter(window, cx);
                                });
                            }),
                    );
                }
                menu
            });
        h_flex()
            .items_center()
            .gap_1()
            .child(
                div()
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child("Search in"),
            )
            .child(div().min_w_0().flex_1().overflow_hidden().child(switch))
            .into_any_element()
    }

    fn choose_search_folder(&mut self, path: &Path, cx: &mut Context<Self>) {
        if self.content.scope.as_deref() == Some(path) {
            return;
        }
        self.content.scope = Some(path.to_owned());
        self.content.stop();
        self.content.phase = Phase::Idle;
        self.content.selected = None;
        self.submit_content(cx);
        cx.notify();
    }

    pub(super) fn result_toolbar(&self, count: usize, cx: &Context<Self>) -> AnyElement {
        let panel = cx.weak_entity();
        let order = self.content.order;
        let sort = Button::new("result-sort")
            .small()
            .ghost()
            .icon(Icons::ArrowUpDown)
            .label(order.label())
            .tooltip("Sort matches")
            .accessibility_label("Sort matches")
            .dropdown_menu(move |mut menu, _, _| {
                for choice in Order::ALL {
                    let panel = panel.clone();
                    menu = menu.item(
                        PopupMenuItem::new(choice.label())
                            .checked(order == choice)
                            .on_click(move |_, window, cx| {
                                let _alive = panel.update(cx, |this, cx| {
                                    this.content.order = choice;
                                    this.content.refresh_order();
                                    window.focus(&this.focus_handle, cx);
                                    cx.notify();
                                });
                            }),
                    );
                }
                menu
            });
        let limit = self.content.limit;
        let panel = cx.weak_entity();
        let count_label = if count == limit {
            format!("Top {limit} matches")
        } else if count == 1 {
            "1 match".to_owned()
        } else {
            format!("{count} matches")
        };
        let count_menu = Button::new("match-limit")
            .xsmall()
            .ghost()
            .label(count_label)
            .child(Icon::new(IconName::ChevronDown).size_3())
            .tooltip(format!("Show up to {limit} best matches"))
            .accessibility_label("Number of best matches")
            .dropdown_menu(move |mut menu, _, _| {
                for n in [20, 50, 100] {
                    let panel = panel.clone();
                    menu = menu.item(
                        PopupMenuItem::new(format!("Top {n}"))
                            .checked(n == limit)
                            .on_click(move |_, _, cx| {
                                let _alive = panel.update(cx, |this, cx| {
                                    this.content.limit = n;
                                    this.content.refresh_order();
                                    cx.notify();
                                });
                            }),
                    );
                }
                menu
            });
        let views = ButtonGroup::new("result-views").compact().small().children(
            [
                ("results-gallery", "Gallery view", Icons::LayoutGrid, true),
                ("results-list", "List view", Icons::List, false),
            ]
            .map(|(id, label, icon, gallery)| {
                Button::new(id)
                    .icon(icon)
                    .tooltip(label)
                    .accessibility_label(label)
                    .selected(self.content.gallery == gallery)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.content.gallery = gallery;
                        if !gallery {
                            this.content.columns = 1;
                        }
                        this.content.refresh_order();
                        cx.notify();
                    }))
            }),
        );
        h_flex()
            .items_center()
            .justify_between()
            .flex_wrap()
            .gap_1()
            .border_t_1()
            .border_color(cx.theme().border)
            .px_2()
            .child(count_menu)
            .child(sort)
            .child(views)
            .into_any_element()
    }

    pub(super) fn skipped_notice(
        &self,
        r: &crate::search::Results,
        cx: &Context<Self>,
    ) -> AnyElement {
        let label = format!("{} skipped", r.failed);
        let disclosure = Button::new("skipped-files")
            .small()
            .ghost()
            .label(label)
            .icon(if self.content.notice == Notice::Expanded {
                IconName::ChevronDown
            } else {
                IconName::ChevronRight
            })
            .tooltip("Show or hide skipped files")
            .on_click(cx.listener(|this, _, _, cx| {
                this.content.notice = if this.content.notice == Notice::Expanded {
                    Notice::Collapsed
                } else {
                    Notice::Expanded
                };
                cx.notify();
            }));
        let row = h_flex()
            .items_center()
            .justify_between()
            .child(disclosure)
            .child(
                Button::new("dismiss-skips")
                    .small()
                    .ghost()
                    .icon(IconName::Close)
                    .tooltip("Dismiss notice")
                    .accessibility_label("Dismiss skipped files notice")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.content.notice = Notice::Dismissed;
                        cx.notify();
                    })),
            );
        let mut notice = v_flex().gap_1().child(row);
        if self.content.notice == Notice::Expanded {
            let mut list = v_flex()
                .id("skipped-details")
                .overflow_y_scroll()
                .max_h_32()
                .gap_1()
                .px_1()
                .text_xs()
                .text_color(cx.theme().muted_foreground);
            for detail in &r.details {
                list = list.child(detail.clone());
            }
            if r.failed > r.details.len() {
                list = list.child(format!("{} more", r.failed - r.details.len()));
            }
            notice = notice.child(list);
        }
        notice.into_any_element()
    }
}

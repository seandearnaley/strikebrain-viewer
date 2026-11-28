//! Folder scope, result ordering and the nonblocking index-issue disclosure.
use super::{ExplorerPanel, Notice, Order, Phase};
use gpui_kit::assets::IconName as Icons;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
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
                                    if let Phase::Matches(r) = &this.content.phase {
                                        this.content.visible = choice.sorted(&r.hits);
                                        if let Some(i) =
                                            this.content.visible.iter().position(|path| {
                                                Some(path) == this.content.selected.as_ref()
                                            })
                                        {
                                            this.content.result_scroll.scroll_to_item(
                                                i,
                                                gpui_kit::ScrollStrategy::Nearest,
                                            );
                                        }
                                    }
                                    window.focus(&this.focus_handle, cx);
                                    cx.notify();
                                });
                            }),
                    );
                }
                menu
            });
        let text = match count {
            1 => "1 match".into(),
            20 => "Top 20 matches".into(),
            n => format!("{n} matches"),
        };
        h_flex()
            .items_center()
            .justify_between()
            .flex_wrap()
            .border_t_1()
            .border_color(cx.theme().border)
            .px_2()
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(text),
            )
            .child(sort)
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

//! The filter block: a text input with a search icon and a clear button,
//! 32 px, and the kind control below it, three equal segments.
//!
//! The input sits in the [`FILTER`] key context: Esc there clears a query,
//! or with none moves focus to the tree.

use explorer::KindFilter;
use gpui_kit::component::h_flex;
use gpui_kit::component::input::Input;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Context, InteractiveElement as _, IntoElement, ParentElement as _, Role, SharedString,
    StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, Window, div,
};

use super::ExplorerPanel;
use super::selection_bar::grouped;
use crate::keys::{CancelFilter, FILTER};
use crate::theme::TABULAR_FIGURES;

/// The kinds in the order the segments show them, with their labels.
const KINDS: [(KindFilter, &str); 4] = [
    (KindFilter::All, "All"),
    (KindFilter::Images, "Images"),
    (KindFilter::Audio, "Audio"),
    (KindFilter::Text, "Text"),
];

impl ExplorerPanel {
    pub(super) fn render_filter_bar(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let kind = self.state.read(cx).kind();
        let match_count = self.filter_match_count(cx);
        let selected = KINDS
            .iter()
            .position(|(each, _)| *each == kind)
            .unwrap_or_default();

        let input = div()
            .min_w_0()
            .flex_1()
            .key_context(FILTER)
            .on_action(cx.listener(Self::cancel_filter))
            .child(
                Input::new(&self.filter)
                    .id("filter")
                    .prefix(
                        Icon::new(IconName::Search)
                            .size_4()
                            .text_color(theme.muted_foreground),
                    )
                    .when_some(match_count, |field, count| {
                        field.suffix(filter_count_badge(count, theme.muted_foreground))
                    })
                    .cleanable(true),
            );

        // A segment takes no keyboard focus on a click: focus stays in the
        // tree or the filter, as with the title bar's buttons.
        let kinds = div()
            .id("kind")
            .test_support()
            .capture_any_mouse_down(|_, window, _| window.prevent_default())
            .child(
                TabBar::new("kinds")
                    .segmented()
                    .small()
                    .w_full()
                    .selected_index(selected)
                    .on_click(cx.listener(|this, ix: &usize, _, cx| {
                        if let Some((kind, _)) = KINDS.get(*ix) {
                            this.state.update(cx, |state, cx| state.set_kind(*kind, cx));
                        }
                    }))
                    .children(KINDS.map(|(_, label)| Tab::new().flex_1().label(label))),
            );

        v_flex()
            .flex_shrink_0()
            .p_2()
            .gap_2()
            .child(h_flex().items_center().child(input))
            .child(kinds)
    }

    fn filter_match_count(&self, cx: &Context<Self>) -> Option<usize> {
        self.state
            .read(cx)
            .explorer()
            .filter(|explorer| explorer.is_filter_active())
            .map(|explorer| {
                let files = explorer
                    .rows()
                    .iter()
                    .filter(|&&id| explorer.tree().is_file(id))
                    .count();
                if files > 0 {
                    files
                } else {
                    explorer.rows().len()
                }
            })
    }

    /// Esc in the filter input.
    fn cancel_filter(&mut self, _: &CancelFilter, window: &mut Window, cx: &mut Context<Self>) {
        if self.filter.read(cx).value().is_empty() {
            self.focus_tree(window, cx);
        } else {
            self.clear_query(window, cx);
        }
    }
}

fn filter_count_badge(count: usize, color: gpui_kit::Hsla) -> impl IntoElement {
    let text: SharedString = grouped(count).into();
    div()
        .id("filter-count")
        .test_support()
        .role(Role::Status)
        .aria_label(text.clone())
        .font_features(TABULAR_FIGURES.clone())
        .text_xs()
        .text_color(color)
        .pr_1()
        .child(text)
}

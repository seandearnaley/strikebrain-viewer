//! The selection bar: "N selected" and a clear button, floating over the
//! bottom of the tree while anything is checked.

use std::rc::Rc;

use gpui_kit::assets::IconName as Icons;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, h_flex,
};
use gpui_kit::{
    App, ClickEvent, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Rems,
    RenderOnce, Role, SharedString, StatefulInteractiveElement as _, Styled as _,
    TestSupportExt as _, Window, div,
};

use crate::theme::TABULAR_FIGURES;

type ActionHandler = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

/// The floating bar. It sits 8 px above the tree's bottom edge.
#[derive(IntoElement)]
pub(super) struct SelectionBar {
    count: usize,
    can_mutate: bool,
    on_compare: ActionHandler,
    on_copy: ActionHandler,
    on_move: ActionHandler,
    on_trash: ActionHandler,
    on_clear: ActionHandler,
}

impl SelectionBar {
    pub(super) fn new(
        count: usize,
        can_mutate: bool,
        on_compare: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
        on_copy: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
        on_move: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
        on_trash: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
        on_clear: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            count,
            can_mutate,
            on_compare: Rc::new(on_compare),
            on_copy: Rc::new(on_copy),
            on_move: Rc::new(on_move),
            on_trash: Rc::new(on_trash),
            on_clear: Rc::new(on_clear),
        }
    }

    /// The bottom padding the list takes while the bar shows: the bar's
    /// 32 px, its 8 px margin, and 8 px of air above it.
    pub(super) fn clearance() -> Rems {
        Rems(3.)
    }
}

impl RenderOnce for SelectionBar {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let text: SharedString = format!("{} selected", grouped(self.count)).into();
        let on_compare = self.on_compare;
        let on_copy = self.on_copy;
        let on_move = self.on_move;
        let on_trash = self.on_trash;
        let on_clear = self.on_clear;
        let can_compare = self.count >= 2;

        div()
            .absolute()
            .left_0()
            .right_0()
            .bottom_2()
            .flex()
            .justify_center()
            .child(
                h_flex()
                    .id("selection-bar")
                    .test_support()
                    .role(Role::Toolbar)
                    .aria_label(text.clone())
                    .occlude()
                    .h_8()
                    .max_w(gpui_kit::relative(0.96))
                    .pl_2()
                    .pr_1()
                    .gap_0p5()
                    .items_center()
                    .rounded(theme.radius_lg)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.popover)
                    .text_color(theme.popover_foreground)
                    .shadow_md()
                    .child(
                        div()
                            .pr_0p5()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .font_features(TABULAR_FIGURES.clone())
                            .whitespace_nowrap()
                            .child(text),
                    )
                    .children(can_compare.then(|| {
                        Button::new("selection-compare")
                            .ghost()
                            .xsmall()
                            .compact()
                            .icon(Icon::new(Icons::Columns2).text_color(theme.muted_foreground))
                            .tooltip("Compare")
                            .accessibility_label("Compare")
                            .on_click(move |event, window, cx| on_compare(event, window, cx))
                    }))
                    .child(
                        Button::new("selection-copy")
                            .ghost()
                            .xsmall()
                            .compact()
                            .icon(Icon::new(Icons::Copy).text_color(theme.muted_foreground))
                            .tooltip("Copy")
                            .accessibility_label("Copy")
                            .on_click(move |event, window, cx| on_copy(event, window, cx)),
                    )
                    .child(
                        Button::new("selection-move")
                            .ghost()
                            .xsmall()
                            .compact()
                            .disabled(!self.can_mutate)
                            .icon(Icon::new(Icons::FolderInput).text_color(theme.muted_foreground))
                            .tooltip("Move to…")
                            .accessibility_label("Move to…")
                            .on_click(move |event, window, cx| on_move(event, window, cx)),
                    )
                    .child(
                        Button::new("selection-trash")
                            .ghost()
                            .xsmall()
                            .compact()
                            .disabled(!self.can_mutate)
                            .icon(Icon::new(Icons::Trash).text_color(theme.danger))
                            .tooltip("Move to Trash")
                            .accessibility_label("Move to Trash")
                            .on_click(move |event, window, cx| on_trash(event, window, cx)),
                    )
                    .child(
                        Button::new("clear-selection")
                            .ghost()
                            .xsmall()
                            .compact()
                            .icon(IconName::Close)
                            .tooltip("Clear")
                            .accessibility_label("Clear")
                            .on_click(move |event, window, cx| on_clear(event, window, cx)),
                    ),
            )
    }
}

fn grouped_digits(digits: &str) -> String {
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (ix, digit) in digits.chars().enumerate() {
        if ix > 0 && (digits.len() - ix).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// `n` with its digits grouped in threes: 1,650,231.
pub(crate) fn grouped(n: usize) -> String {
    grouped_digits(&n.to_string())
}

pub(crate) fn grouped_u64(n: u64) -> String {
    grouped_digits(&n.to_string())
}

pub(crate) fn counted(n: u64, one: &str) -> String {
    format!("{} {one}{}", grouped_u64(n), if n == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use super::grouped;

    #[test]
    fn digits_group_in_threes() {
        assert_eq!(grouped(0), "0");
        assert_eq!(grouped(999), "999");
        assert_eq!(grouped(1_000), "1,000");
        assert_eq!(grouped(65_536), "65,536");
        assert_eq!(grouped(1_650_231), "1,650,231");
    }
}

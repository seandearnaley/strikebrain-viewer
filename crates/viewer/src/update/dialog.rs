use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::{DialogEntrance, DialogFooter};
use gpui_kit::component::text::{TextView, TextViewState, TextViewStyle};
use gpui_kit::component::{ActiveTheme as _, Sizable as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, ClickEvent, Context, Entity, ImageCacheError, ImageSource,
    InteractiveElement as _, IntoElement, MouseButton, ParentElement as _, Render, Role,
    StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, Window, div, px, rems,
};

use super::{Offer, install_label, notes};
use crate::theme::TABULAR_FIGURES;

type InstallAction = Rc<dyn Fn(&mut Window, &mut App)>;

struct UpdateNotesView {
    offer: Offer,
    markdown: Option<Entity<TextViewState>>,
}

impl UpdateNotesView {
    fn new(offer: Offer, cx: &mut Context<Self>) -> Self {
        let markdown = offer
            .notes
            .as_deref()
            .map(|text| cx.new(|cx| TextViewState::markdown(text, cx).selectable(true)));
        Self { offer, markdown }
    }
}

impl Render for UpdateNotesView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let notes_height = (window.viewport_size().height - px(250.)).clamp(px(220.), px(380.));
        let meta = match &self.offer.published {
            Some(date) => format!(
                "Version {} → {} · {date}",
                self.offer.running, self.offer.version
            ),
            None => format!("Version {} → {}", self.offer.running, self.offer.version),
        };

        let body = if let Some(markdown) = &self.markdown {
            TextView::new(markdown)
                .scrollable(true)
                .selectable(true)
                .style(notes_style())
                .link(|link, _| notes::is_safe_release_link(&link.url).then(|| link.clone()))
                .on_link_click(|url, event, _, cx| {
                    if is_activation(event) && notes::is_safe_release_link(url) {
                        cx.open_url(url);
                    }
                })
                .image_source(|_| {
                    ImageSource::from(|_: &mut Window, _: &mut App| {
                        Some(Err(ImageCacheError::Asset(
                            "images are disabled in release notes".into(),
                        )))
                    })
                })
                .code_block_actions(|_, _, _| div())
                .text_sm()
                .size_full()
                .px_4()
                .py_3()
                .into_any_element()
        } else {
            div()
                .id("update-notes-empty")
                .test_support()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .px_4()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child("No release notes for this version.")
                .into_any_element()
        };

        v_flex()
            .w_full()
            .gap_3()
            .child(
                div()
                    .id("update-meta")
                    .test_support()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .font_features(TABULAR_FIGURES.clone())
                    .child(meta),
            )
            .child(
                div()
                    .id("update-notes")
                    .test_support()
                    .role(Role::Document)
                    .aria_label(format!("Release notes for version {}", self.offer.version))
                    .w_full()
                    .h(notes_height)
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.sidebar)
                    .overflow_hidden()
                    .child(body),
            )
    }
}

pub(crate) fn open(
    offer: Offer,
    on_install: impl Fn(&mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) {
    let title = format!("Strikebrain Viewer {}", offer.version);
    let action_label = install_label(offer.how);
    let page = (!offer.opens_page).then(|| offer.page.clone()).flatten();
    let on_install: InstallAction = Rc::new(on_install);
    let body = cx.new(|cx| UpdateNotesView::new(offer, cx));

    window.open_dialog(cx, move |dialog, _, _| {
        let body = body.clone();
        let on_install = Rc::clone(&on_install);
        let later = Button::new("update-later")
            .small()
            .label("Later")
            .on_click(|_, window, cx| window.close_dialog(cx));
        let install = Button::new("update-install")
            .primary()
            .small()
            .label(action_label)
            .on_click(move |_, window, cx| {
                window.close_dialog(cx);
                on_install(window, cx);
            });
        let footer = if let Some(page) = page.clone() {
            DialogFooter::new()
                .w_full()
                .justify_between()
                .items_center()
                .child(
                    Button::new("update-release-page")
                        .ghost()
                        .small()
                        .label("Release Page")
                        .on_click(move |_, _, cx| {
                            if notes::is_safe_release_link(&page) {
                                cx.open_url(&page);
                            }
                        }),
                )
                .child(h_flex().gap_2().child(later).child(install))
        } else {
            DialogFooter::new().child(later).child(install)
        };

        dialog
            .title(title.clone())
            .width(px(560.))
            .centered()
            .entrance(DialogEntrance::None)
            .content(move |content, _, _| {
                content
                    .min_h_0()
                    .overflow_hidden()
                    .gap_0()
                    .child(body.clone())
            })
            .footer(footer)
    });
}

fn notes_style() -> TextViewStyle {
    TextViewStyle::default()
        .paragraph_gap(rems(0.5))
        .heading_font_size(|level, _| match level {
            1 => px(16.),
            2 => px(14.5),
            3 => px(13.5),
            _ => px(13.),
        })
}

fn is_activation(event: &ClickEvent) -> bool {
    match event {
        ClickEvent::Mouse(click) => {
            matches!(click.up.button, MouseButton::Left | MouseButton::Middle)
        }
        ClickEvent::Keyboard(_) => true,
        ClickEvent::Touch(click) => !click.long_press,
    }
}

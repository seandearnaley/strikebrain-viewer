use gpui_kit::assets::IconName as AssetIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::kbd::Kbd;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Action, AnyElement, App, FontWeight, IntoElement, ParentElement as _, Role, Styled as _,
    TestSupportExt as _, Window, container_query, div, prelude::*, px,
};

use crate::assets::BRAND_MARK_PATH;
use crate::commands::KeymapState;
use crate::keys::{
    self, AddFolder, EXPLORER, FocusNext, FocusPrevious, FolderAtlasView, FolderGalleryView,
    FolderListView, FolderStorageView, OpenSearch, Present, STAGE, ToggleCheck, ToggleWelcomeTips,
};

use super::EmptyStage;

const SHOW_TIP_SHORTCUTS_WIDTH: f32 = 400.0;
const SHOW_TIPS_CARD_WIDTH: f32 = 360.0;
const SHOW_TIPS_CARD_HEIGHT: f32 = 460.0;
const SHOW_IDLE_SHORTCUTS_WIDTH: f32 = 340.0;

pub(super) fn render_empty_stage(kind: EmptyStage) -> Option<AnyElement> {
    match kind {
        EmptyStage::None => None,
        EmptyStage::Welcome => Some(render_workspace_empty(true)),
        EmptyStage::QuietEmpty => Some(render_workspace_empty(false)),
        EmptyStage::NoSelection => Some(render_no_selection()),
    }
}

fn brand_badge(muted: bool, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    div()
        .size_10()
        .flex_shrink_0()
        .rounded(theme.radius_lg)
        .bg(theme.muted)
        .border_1()
        .border_color(theme.border)
        .flex()
        .items_center()
        .justify_center()
        .child(
            Icon::empty()
                .path(BRAND_MARK_PATH)
                .size_6()
                .text_color(if muted {
                    theme.muted_foreground
                } else {
                    theme.foreground
                }),
        )
}

fn key_tag(id: &'static str, key: String) -> AnyElement {
    div()
        .id(id)
        .test_support()
        .aria_label(key.clone())
        .child(Kbd::label(key).outline())
        .into_any_element()
}

fn search_key(window: &Window) -> Option<AnyElement> {
    keys::hint(&OpenSearch, None, window).map(|key| key_tag("key-search", key))
}

fn layouts_key(window: &Window) -> Option<AnyElement> {
    let modifier = if cfg!(target_os = "macos") {
        "⌘"
    } else {
        "Ctrl+"
    };
    let layouts: [&dyn Action; 4] = [
        &FolderGalleryView,
        &FolderListView,
        &FolderStorageView,
        &FolderAtlasView,
    ];
    let unchanged = layouts.into_iter().zip(1..).all(|(layout, number)| {
        keys::hint(layout, None, window) == Some(format!("{modifier}{number}"))
    });
    unchanged.then(|| key_tag("key-layouts", format!("{modifier}1–4")))
}

fn select_and_present_key(window: &Window) -> Option<AnyElement> {
    keys::hint(&ToggleCheck, Some(EXPLORER), window)
        .filter(|key| keys::hint(&Present, Some(STAGE), window).as_ref() == Some(key))
        .map(|key| key_tag("key-select-and-present", key))
}

fn arrows_key(window: &Window) -> Option<AnyElement> {
    let arrows: [(&dyn Action, &str); 2] = [(&FocusPrevious, "up"), (&FocusNext, "down")];
    let unchanged = arrows.into_iter().all(|(action, key)| {
        keys::hint(action, Some(EXPLORER), window) == Some(KeymapState::format_for_platform(key))
    });
    unchanged.then(|| key_tag("key-arrows", "↑↓".to_owned()))
}

fn add_folder_button() -> Button {
    Button::new("stage-add-folder")
        .primary()
        .icon(Icon::new(AssetIcon::FolderPlus))
        .label("Add Folder")
        .tooltip_with_action("Add Folder", &AddFolder, None)
        .accessibility_label("Add Folder")
        .on_click(|_, window, cx| {
            window.dispatch_action(Box::new(AddFolder), cx);
        })
}

fn muted_toggle_button(
    id: &'static str,
    label: &'static str,
    tip: &'static str,
    cx: &App,
) -> Button {
    let muted = cx.theme().muted_foreground;
    Button::new(id)
        .xsmall()
        .ghost()
        .compact()
        .tooltip(tip)
        .accessibility_label(tip)
        .on_click(|_, window, cx| {
            window.dispatch_action(Box::new(ToggleWelcomeTips), cx);
        })
        .child(div().text_xs().text_color(muted).child(label))
}

fn drop_hint(wide_copy: bool, window: &Window, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let key = keys::hint(&AddFolder, None, window);
    let drop = match (key.is_some(), wide_copy) {
        (true, true) => "or drop folders and files anywhere",
        (true, false) => "or drop folders here",
        (false, true) => "Drop folders and files anywhere",
        (false, false) => "Drop folders here",
    };
    h_flex()
        .flex_wrap()
        .items_center()
        .justify_center()
        .gap_1p5()
        .text_xs()
        .text_color(theme.muted_foreground)
        .when_some(key, |row, key| {
            row.child("Press").child(key_tag("key-add-folder", key))
        })
        .child(drop)
}

fn tip_row(
    icon: Icon,
    title: &'static str,
    detail: &'static str,
    shortcut: Option<AnyElement>,
    cx: &App,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    h_flex()
        .w_full()
        .items_center()
        .justify_between()
        .gap_3()
        .child(
            h_flex()
                .flex_1()
                .min_w_0()
                .items_start()
                .gap_2p5()
                .child(
                    div()
                        .pt(px(2.))
                        .flex_shrink_0()
                        .child(icon.size_3p5().text_color(theme.muted_foreground)),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_0p5()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.foreground)
                                .child(title),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(detail),
                        ),
                ),
        )
        .children(shortcut)
}

fn quick_tips_card(show_shortcuts: bool, window: &Window, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let shown = |key: fn(&Window) -> Option<AnyElement>| key(window).filter(|_| show_shortcuts);
    let card_bg = theme
        .secondary
        .opacity(if theme.is_dark() { 0.45 } else { 0.65 });
    v_flex()
        .id("welcome-tips")
        .test_support()
        .role(Role::Region)
        .aria_label("Quick tips")
        .w_full()
        .max_w(px(424.))
        .mt_1()
        .rounded(theme.radius_lg)
        .border_1()
        .border_color(theme.border)
        .bg(card_bg)
        .px_4()
        .py_3()
        .gap_2p5()
        .child(
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.muted_foreground)
                        .child("Quick tips"),
                )
                .child(muted_toggle_button(
                    "welcome-hide-tips",
                    "Hide",
                    "Hide tips",
                    cx,
                )),
        )
        .child(div().w_full().h(px(1.)).bg(theme.border))
        .child(tip_row(
            Icon::new(AssetIcon::LayoutGrid),
            "Browse views",
            "Gallery, List, Storage, and Atlas",
            shown(layouts_key),
            cx,
        ))
        .child(tip_row(
            Icon::new(IconName::Search),
            "Search everywhere",
            "Instant text search, plus optional semantic search",
            shown(search_key),
            cx,
        ))
        .child(tip_row(
            Icon::new(AssetIcon::Play),
            "Select and present",
            "Check files for a gallery, or present fullscreen",
            shown(select_and_present_key),
            cx,
        ))
}

fn render_welcome_body(
    show_card: bool,
    show_shortcuts: bool,
    compact_y: bool,
    window: &Window,
    cx: &App,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    v_flex()
        .w_full()
        .max_w(px(440.))
        .items_center()
        .gap(if compact_y { px(14.) } else { px(18.) })
        .child(
            v_flex()
                .w_full()
                .items_center()
                .gap_2()
                .text_center()
                .child(brand_badge(false, cx))
                .child(
                    div()
                        .id("welcome-title")
                        .test_support()
                        .role(Role::Heading)
                        .aria_label("Strikebrain Viewer")
                        .mt_1()
                        .text_base()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child("Strikebrain Viewer"),
                )
                .child(
                    div()
                        .max_w(px(368.))
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(
                            "Open a folder to browse, preview, and search text, \
                             images, PDFs, audio, and video. Everything stays local.",
                        ),
                ),
        )
        .child(
            v_flex()
                .items_center()
                .gap_2p5()
                .child(add_folder_button())
                .child(drop_hint(show_shortcuts, window, cx)),
        )
        .when(show_card, |col| {
            col.child(quick_tips_card(show_shortcuts, window, cx))
        })
}

fn render_quiet_body(compact_y: bool, window: &Window, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    v_flex()
        .w_full()
        .max_w(px(440.))
        .items_center()
        .gap(if compact_y { px(12.) } else { px(16.) })
        .child(
            v_flex()
                .items_center()
                .gap_2p5()
                .text_center()
                .child(brand_badge(true, cx))
                .child(
                    div()
                        .id("empty-title")
                        .test_support()
                        .role(Role::Heading)
                        .aria_label("No Folders Open")
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child("No Folders Open"),
                ),
        )
        .child(
            v_flex()
                .items_center()
                .gap_2p5()
                .child(add_folder_button())
                .child(drop_hint(false, window, cx)),
        )
        .child(muted_toggle_button(
            "welcome-show-tips",
            "Show quick tips",
            "Show quick tips",
            cx,
        ))
}

fn render_workspace_empty(show_intro: bool) -> AnyElement {
    let id = if show_intro {
        "stage-welcome"
    } else {
        "stage-empty"
    };
    let aria = if show_intro {
        "Welcome to Strikebrain Viewer"
    } else {
        "No Folders Open"
    };
    div()
        .id(id)
        .test_support()
        .role(Role::Region)
        .aria_label(aria)
        .size_full()
        .child(container_query(move |size, window, cx| {
            let show_card =
                size.width >= px(SHOW_TIPS_CARD_WIDTH) && size.height >= px(SHOW_TIPS_CARD_HEIGHT);
            let show_shortcuts = size.width >= px(SHOW_TIP_SHORTCUTS_WIDTH);
            let compact_y = size.height < px(540.);
            let content = if show_intro {
                render_welcome_body(show_card, show_shortcuts, compact_y, window, cx)
                    .into_any_element()
            } else {
                render_quiet_body(compact_y, window, cx).into_any_element()
            };
            div().size_full().overflow_y_scrollbar().child(
                v_flex()
                    .w_full()
                    .min_h(size.height)
                    .items_center()
                    .justify_center()
                    .px_6()
                    .py(if compact_y { px(16.) } else { px(28.) })
                    .child(content),
            )
        }))
        .into_any_element()
}

fn idle_shortcut(shortcut: AnyElement, label: &'static str, cx: &App) -> AnyElement {
    h_flex()
        .items_center()
        .gap_1p5()
        .text_xs()
        .text_color(cx.theme().muted_foreground)
        .child(shortcut)
        .child(label)
        .into_any_element()
}

fn render_no_selection() -> AnyElement {
    div()
        .id("stage-idle")
        .test_support()
        .role(Role::Region)
        .aria_label("Select a file or folder to preview")
        .size_full()
        .child(container_query(|size, window, cx| {
            let show_shortcuts = size.width >= px(SHOW_IDLE_SHORTCUTS_WIDTH);
            v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_3()
                .px_6()
                .text_center()
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child("Select a file or folder to preview"),
                )
                .when(show_shortcuts, |col| {
                    let select = keys::hint(&ToggleCheck, Some(EXPLORER), window);
                    let select = select.map(|key| key_tag("key-select", key));
                    let shortcuts = [
                        (arrows_key(window), "Preview"),
                        (select, "Select"),
                        (search_key(window), "Search"),
                    ];
                    col.child(
                        h_flex()
                            .flex_wrap()
                            .items_center()
                            .justify_center()
                            .gap_x_4()
                            .gap_y_1p5()
                            .children(
                                shortcuts
                                    .into_iter()
                                    .filter_map(|(key, does)| Some(idle_shortcut(key?, does, cx))),
                            ),
                    )
                })
        }))
        .into_any_element()
}

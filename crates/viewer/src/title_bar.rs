//! The window's title bar: the Kit's `TitleBar`, one row across the top of
//! the window above both panes, in place of the system's title bar and the
//! explorer's toolbar.
//!
//! Its part over the explorer is exactly as wide as the explorer, so the
//! rule beside it continues the split's divider: the traffic lights'
//! room and the sidebar button, then More at its right end,
//! and the scan's progress along its bottom edge. While the explorer is
//! hidden the part holds only the lights' room and the sidebar button, and
//! no rule is drawn. Its part over the stage holds Back and Forward, the
//! stage's title, Search, Related and Present, and an update ready to
//! install. Its buttons dispatch the window's actions, which the root view
//! handles, so a button, a menu item and a key run the same code. Windows
//! and Linux draw no menu bar, so there More ends with the update commands.
//! More always shows; with nothing open it leaves out the explorer's
//! commands.
//!
//! The Kit pads its bar 80 px on macOS (12 px elsewhere) for the traffic
//! lights; this bar zeroes that padding and keeps the room inside its
//! explorer part, which can then start at the window's edge. In fullscreen
//! no lights show: on macOS and Windows the Kit adds `rems(0.75)` to the
//! outer padding our `.pl_0()` zeroes (so we keep 12 px here), while Linux
//! still pads its inner row `rems(0.75)` itself.
//!
//! The split draws its divider as the first pixel of the stage's side, so
//! the rule is the stage part's left border rather than the explorer
//! part's right one: there it continues the divider exactly.

use explorer::{HeldNode, NodeId};
use gpui_kit::assets::IconName as Icons;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Selectable as _, Sizable as _, TitleBar,
    h_flex,
};
use gpui_kit::{
    Action, Anchor, App, IntoElement, ParentElement as _, Pixels, Role, SharedString, Styled as _,
    TestSupportExt as _, Window, div, prelude::*, px, rems,
};

use crate::keys::{
    AppearanceDark, AppearanceLight, AppearanceSystem, CheckForUpdates, CollapseAll, DeselectAll,
    ExpandAll, GoBack, GoForward, OpenCommandPalette, OpenInFullWindow, OpenKeyboardShortcuts,
    OpenMcpControlCenter, OpenSearch, Refresh, SelectAllFiles, ShowUpdate, StartPresenting,
    ToggleCheckAutomatically, ToggleInspector, ToggleRelated, ToggleShowIgnored, ToggleSidebar,
};
use crate::state::{AppState, ScanStatus};
use crate::theme::Appearance;
use crate::update::{Offer, Updater};

/// The traffic lights' room at the bar's left, as the Kit's bar leaves it:
/// in fullscreen Linux still pads its inner bar `rems(0.75)`, while macOS and
/// Windows merge that inset into the outer padding our `.pl_0()` zeroes.
fn lead(fullscreen: bool) -> Pixels {
    if fullscreen {
        if cfg!(target_os = "linux") {
            px(0.)
        } else {
            px(12.)
        }
    } else if cfg!(target_os = "macos") {
        px(80.)
    } else {
        px(12.)
    }
}

/// A 24 px ghost icon button whose tooltip is its accessible name, and
/// which dispatches `action`.
fn command(
    id: &'static str,
    icon: impl Into<Icon>,
    label: &'static str,
    action: impl Action,
) -> Button {
    Button::new(id)
        .ghost()
        .small()
        .icon(icon)
        .tooltip(label)
        .accessibility_label(label)
        .on_click(move |_, window, cx| window.dispatch_action(action.boxed_clone(), cx))
}

pub(crate) fn quick_bar(title: &SharedString, window: &Window, cx: &App) -> TitleBar {
    let fullscreen = window.is_fullscreen();
    TitleBar::new()
        .bg(cx.theme().background)
        .border_color(cx.theme().border)
        .pl_0()
        .child(
            h_flex()
                .id("quick-bar")
                .test_support()
                .flex_1()
                .w_0()
                .min_w_0()
                .h_full()
                .items_center()
                .gap_2()
                .pl(lead(fullscreen))
                .pr_2()
                .child(
                    div()
                        .id("quick-title")
                        .test_support()
                        .role(Role::Label)
                        .aria_label(title.clone())
                        .min_w_0()
                        .truncate()
                        .text_sm()
                        .text_color(cx.theme().foreground)
                        .child(title.clone()),
                )
                .child(div().flex_1())
                .child(command(
                    "quick-open-full",
                    Icons::Maximize2,
                    "Open in Full Window",
                    OpenInFullWindow,
                )),
        )
}

/// The bar for `state`. Its part over the explorer is `explorer` wide, or
/// `None` while the explorer is hidden. With an `updater`, it shows the
/// update ready to install and, where there is no menu bar, the update
/// commands.
pub(crate) fn window_bar(
    app_state: &gpui_kit::Entity<AppState>,
    explorer: Option<Pixels>,
    appearance: Appearance,
    updater: Option<&Updater>,
    mcp_mode: crate::McpAccessMode,
    window: &Window,
    cx: &App,
) -> TitleBar {
    let state = app_state.read(cx);
    let fullscreen = window.is_fullscreen();
    let linux_fullscreen = fullscreen && cfg!(target_os = "linux");
    // In fullscreen the Kit's inner row starts this far in.
    let inset = if linux_fullscreen {
        rems(0.75).to_pixels(window.rem_size())
    } else {
        px(0.)
    };
    // macOS has the update commands in its app menu.
    let automatic = updater
        .filter(|_| !cfg!(target_os = "macos"))
        .map(Updater::automatic);
    let stage_width = (window.viewport_size().width - explorer.unwrap_or(px(0.))).max(px(0.));
    TitleBar::new()
        .bg(if linux_fullscreen && explorer.is_some() {
            cx.theme().sidebar
        } else {
            cx.theme().background
        })
        .border_color(cx.theme().border)
        .pl_0()
        .child(explorer_part(
            state,
            explorer.map(|width| width - inset),
            lead(fullscreen),
            appearance,
            automatic,
            cx,
        ))
        .child(stage_part(
            app_state,
            explorer.is_some(),
            stage_width,
            updater,
            mcp_mode,
            cx,
        ))
}

/// The part over the explorer: `width` wide, or only the lights' room and
/// the sidebar button while the explorer is hidden. With `automatic`, More
/// ends with the update commands.
fn explorer_part(
    state: &AppState,
    width: Option<Pixels>,
    lead: Pixels,
    appearance: Appearance,
    automatic: Option<bool>,
    cx: &App,
) -> impl IntoElement {
    let part = h_flex()
        .id("bar-explorer")
        .test_support()
        .h_full()
        .flex_shrink_0()
        .items_center()
        .gap_1()
        // The lights' room, before the sidebar button.
        .pl(lead)
        .child(sidebar_button(width.is_none()));
    let Some(width) = width else {
        return part;
    };
    let open = !state.is_empty();
    let slow =
        state.explorer().is_none() && matches!(state.status(), ScanStatus::Scanning { slow: true });
    let warning = state.watch_error().cloned();
    part.w(width)
        .bg(cx.theme().sidebar)
        .pr_2()
        .relative()
        // Empty, so the window moves from here.
        .child(div().flex_1())
        .when_some(warning, |part, message| {
            part.child(warning_refresh(&message, cx))
        })
        .child(more(state, open, appearance, automatic))
        .when(slow, |part| {
            part.child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .bottom_0()
                    .child(Progress::new("scan-progress").loading(true).xsmall()),
            )
        })
}

/// Hides or shows the explorer: the Kit's panel icons. A Kit `Button`, not
/// the Kit's `SidebarToggleButton`, which takes no tooltip.
fn sidebar_button(hidden: bool) -> Button {
    let (icon, label) = if hidden {
        (Icons::PanelLeftOpen, "Show Sidebar")
    } else {
        (Icons::PanelLeftClose, "Hide Sidebar")
    };
    command("sidebar", icon, label, ToggleSidebar)
}

/// Refresh in the warning colour, while a folder's changes are not
/// followed: its tooltip says why.
fn warning_refresh(message: &SharedString, cx: &App) -> Button {
    Button::new("refresh")
        .ghost()
        .small()
        .icon(Icon::new(IconName::RefreshCw).text_color(cx.theme().warning))
        .tooltip(format!(
            "Refresh. Changes on disk are not followed: {message}"
        ))
        .accessibility_label("Refresh")
        .on_click(|_, window, cx| window.dispatch_action(Box::new(Refresh), cx))
}

/// More (…): Search…, Index Settings… and Appearance, and with something
/// `open` the explorer's commands, each showing its key. With `automatic`,
/// it ends with Check for Updates… and Check Automatically, checked as
/// `automatic` says.
fn more(
    state: &AppState,
    open: bool,
    appearance: Appearance,
    automatic: Option<bool>,
) -> impl IntoElement {
    let has_tree = state.explorer().is_some();
    let partial = state
        .explorer()
        .is_some_and(|e| e.tree().folders().any(|top| e.tree().is_partial(top)));
    let expand = if partial {
        "Expand Listed Folders"
    } else {
        "Expand All"
    };
    let select = if partial {
        "Select Listed Files"
    } else {
        "Select All"
    };
    let checked = state.selected_count() > 0;
    let shows_ignored = state.shows_ignored();
    Button::new("more")
        .ghost()
        .small()
        .icon(Icons::Ellipsis)
        .tooltip("More")
        .accessibility_label("More")
        .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, window, cx| {
            menu.menu("Command Palette…", Box::new(OpenCommandPalette))
                .menu_with_disabled("Search…", Box::new(OpenSearch), !open)
                .menu(
                    "Index Settings…",
                    Box::new(crate::keys::ManageContentSearch),
                )
                .when(open, |menu| {
                    menu.menu_with_disabled(expand, Box::new(ExpandAll), !has_tree)
                        .menu_with_disabled("Collapse All", Box::new(CollapseAll), !has_tree)
                        .separator()
                        .menu_with_check("Show Ignored", shows_ignored, Box::new(ToggleShowIgnored))
                        .menu("Refresh", Box::new(Refresh))
                        .separator()
                        .menu_with_disabled(select, Box::new(SelectAllFiles), !has_tree)
                        .menu_with_disabled("Deselect All", Box::new(DeselectAll), !checked)
                })
                .separator()
                .submenu("Appearance", window, cx, move |menu, _, _| {
                    menu.menu_with_check(
                        "System",
                        appearance == Appearance::System,
                        Box::new(AppearanceSystem),
                    )
                    .menu_with_check(
                        "Light",
                        appearance == Appearance::Light,
                        Box::new(AppearanceLight),
                    )
                    .menu_with_check(
                        "Dark",
                        appearance == Appearance::Dark,
                        Box::new(AppearanceDark),
                    )
                })
                .separator()
                .menu("Keyboard Shortcuts…", Box::new(OpenKeyboardShortcuts))
                .menu("MCP Server…", Box::new(OpenMcpControlCenter))
                .when_some(automatic, |menu, on| {
                    menu.separator()
                        .menu("Check for Updates…", Box::new(CheckForUpdates))
                        .menu_with_check(
                            "Check Automatically",
                            on,
                            Box::new(ToggleCheckAutomatically),
                        )
                })
        })
}

/// The part over the stage: Back and Forward, its title, the update
/// `offer` if any, and Present. Beside the explorer its left border is the
/// rule that continues the split's divider.
fn stage_part(
    app_state: &gpui_kit::Entity<AppState>,
    beside_explorer: bool,
    stage_width: Pixels,
    updater: Option<&Updater>,
    mcp_mode: crate::McpAccessMode,
    cx: &App,
) -> impl IntoElement {
    let state = app_state.read(cx);
    let reserved = if state.is_empty() {
        px(130.)
    } else if updater.and_then(Updater::offer).is_some() {
        px(420.)
    } else {
        px(290.)
    };
    let available_title = (stage_width - reserved).max(px(120.));
    h_flex()
        .id("bar-stage")
        .test_support()
        .bg(cx.theme().background)
        // The rest of the row, whatever the title's length. The Kit's row
        // holding both parts does not shrink and sets no minimum width, so
        // it is at least as wide as its content's narrowest layout, which
        // counts the whole title unless this part's own width is zero; the
        // title then truncates and Present stays at the right end.
        .flex_1()
        .w_0()
        .min_w_0()
        .h_full()
        .items_center()
        .gap_1()
        .px_2()
        .when(beside_explorer, |part| {
            part.border_l_1().border_color(cx.theme().border)
        })
        .child(command("back", Icons::ChevronLeft, "Back", GoBack).disabled(!state.can_go_back()))
        .child(
            command("forward", Icons::ChevronRight, "Forward", GoForward)
                .disabled(!state.can_go_forward()),
        )
        .when_some(state.stage_title(), |part, title| {
            part.child(
                div()
                    .id("stage-title")
                    .test_support()
                    .role(Role::Label)
                    .aria_label(title.clone())
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .text_color(cx.theme().foreground)
                    .child(breadcrumbs(app_state, title, available_title, cx)),
            )
        })
        // Empty, so the window moves from here.
        .child(div().flex_1())
        .when_some(
            (!beside_explorer)
                .then(|| state.folder_activity())
                .flatten(),
            |part, label| part.child(activity_label("folder-activity", label, cx)),
        )
        .when_some(updater.and_then(Updater::activity), |part, label| {
            part.child(activity_label("update-activity", label, cx))
        })
        .when_some(updater.and_then(Updater::offer), |part, offer| {
            part.child(update_button(offer))
        })
        .when(!mcp_mode.is_off(), |part| {
            part.child(mcp_status_pill(mcp_mode, cx))
        })
        .when(!state.is_empty(), |part| {
            part.child(search_pill(state.shows_search(), cx))
        })
        .when(!state.is_empty(), |part| {
            let inspector_open = state.shows_inspector();
            let label = if inspector_open {
                "Hide Inspector"
            } else {
                "Show Inspector"
            };
            let disabled = !state.can_toggle_inspector();
            part.child(
                command("inspector-toggle", Icons::Info, label, ToggleInspector)
                    .selected(inspector_open)
                    .disabled(disabled),
            )
        })
        .when(!state.is_empty(), |part| {
            let related_open = state.shows_related();
            let (icon, label) = if related_open {
                (Icons::PanelRightClose, "Hide Related")
            } else {
                (Icons::PanelRightOpen, "Show Related")
            };
            let disabled = !state.can_toggle_related();
            part.child(
                command("related-toggle", icon, label, ToggleRelated)
                    .selected(related_open)
                    .disabled(disabled),
            )
        })
        .child(
            command("present", Icons::Play, "Present", StartPresenting)
                .disabled(!state.can_present()),
        )
}

fn mcp_status_pill(mode: crate::McpAccessMode, cx: &App) -> Button {
    Button::new("mcp-status-pill")
        .ghost()
        .small()
        .icon(Icon::new(Icons::Radio).text_color(cx.theme().primary))
        .label("MCP")
        .tooltip(format!("MCP Server ({})", mode.label()))
        .accessibility_label(format!("MCP Server ({})", mode.label()))
        .on_click(|_, window, cx| window.dispatch_action(Box::new(OpenMcpControlCenter), cx))
}

/// Crisp Title Bar search entry pill showing the platform shortcut (`⌘K` / `Ctrl+K`).
fn search_pill(active: bool, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let shortcut = if cfg!(target_os = "macos") {
        "⌘K"
    } else {
        "Ctrl+K"
    };
    let bg = if active {
        theme.accent
    } else {
        theme
            .muted
            .opacity(if theme.is_dark() { 0.55 } else { 0.65 })
    };
    let hover = theme
        .accent
        .opacity(if theme.is_dark() { 0.8 } else { 0.9 });
    h_flex()
        .id("title-search")
        .test_support()
        .role(Role::Button)
        .aria_label("Search")
        .h_6()
        .px_2()
        .gap_1p5()
        .items_center()
        .rounded_md()
        .border_1()
        .border_color(if active {
            theme.ring.opacity(0.55)
        } else {
            theme.border
        })
        .bg(bg)
        .cursor_pointer()
        .hover(move |s| s.bg(hover))
        .on_click(|_, window, cx| window.dispatch_action(Box::new(OpenSearch), cx))
        .child(
            Icon::new(IconName::Search)
                .size_3p5()
                .text_color(theme.muted_foreground),
        )
        .child(
            div()
                .text_xs()
                .text_color(if active {
                    theme.foreground
                } else {
                    theme.muted_foreground
                })
                .child("Search"),
        )
        .child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground.opacity(0.8))
                .child(shortcut),
        )
}

pub(crate) fn activity_label(
    id: &'static str,
    label: SharedString,
    cx: &App,
) -> impl IntoElement + use<> {
    div()
        .id(id)
        .test_support()
        .role(Role::Status)
        .aria_label(label.clone())
        .min_w_0()
        .truncate()
        .text_xs()
        .text_color(cx.theme().muted_foreground)
        .child(label)
}

/// The update ready to install: the Kit's primary button, small, opening the
/// release notes dialog. Its tooltip gives the version, and the Kit gives
/// the tooltip to assistive technology as the button's description.
fn update_button(offer: &Offer) -> Button {
    Button::new("update")
        .primary()
        .small()
        .label("Update Available")
        .tooltip(format!("Version {}", offer.version))
        .on_click(|_, window, cx| window.dispatch_action(Box::new(ShowUpdate), cx))
}

/// Whether a breadcrumb trail of `names` should collapse its middle segments
/// into a `…` overflow menu for a title slot of `available_px`.
#[expect(
    clippy::cast_precision_loss,
    reason = "segment counts and character counts are small UI dimensions"
)]
fn should_collapse_breadcrumbs(names: &[&str], available_px: f32) -> bool {
    if names.len() <= 3 {
        return false;
    }
    if names.len() >= 5 {
        return true;
    }
    let estimated: f32 = names
        .iter()
        .map(|n| n.chars().count() as f32 * 7.8)
        .sum::<f32>()
        + (names.len() - 1) as f32 * 22.0;
    estimated > available_px
}

fn crumb_separator(cx: &App) -> impl IntoElement + use<> {
    Icon::new(Icons::ChevronRight)
        .size_3p5()
        .flex_shrink_0()
        .text_color(cx.theme().muted_foreground)
}

fn crumb_link(
    id: &'static str,
    name: String,
    node: HeldNode,
    state: gpui_kit::Entity<AppState>,
    max_width: Pixels,
    cx: &App,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let hover = theme.foreground;
    div()
        .id(id)
        .test_support()
        .role(Role::Link)
        .aria_label(name.clone())
        .min_w_0()
        .max_w(max_width)
        .truncate()
        .cursor_pointer()
        .text_color(theme.muted_foreground)
        .hover(move |s| s.text_color(hover))
        .on_click(move |_, _, cx| {
            state.update(cx, |state, cx| state.navigate(node, cx));
        })
        .child(name)
}

fn collapsed_breadcrumbs(
    state: &gpui_kit::Entity<AppState>,
    tree: &explorer::Tree,
    ancestors: &[NodeId],
    cx: &App,
) -> gpui_kit::AnyElement {
    let len = ancestors.len();
    let root = ancestors[0];
    let parent = ancestors[len - 2];
    let current = ancestors[len - 1];
    let middle: Vec<(HeldNode, String)> = ancestors[1..len - 2]
        .iter()
        .map(|&id| (tree.hold(id), tree.name(id).to_owned()))
        .collect();
    let menu_state = state.clone();
    let overflow = Button::new("breadcrumb-overflow")
        .ghost()
        .xsmall()
        .compact()
        .icon(Icons::Ellipsis)
        .tooltip("Parent folders")
        .accessibility_label("Parent folders")
        .dropdown_menu_with_anchor(Anchor::TopLeft, move |mut menu, _, _| {
            for (node, name) in &middle {
                let node = *node;
                let nav = menu_state.clone();
                menu = menu.item(
                    PopupMenuItem::new(name.clone())
                        .icon(Icons::Folder)
                        .on_click(move |_, _, cx| {
                            nav.update(cx, |s, cx| s.navigate(node, cx));
                        }),
                );
            }
            menu
        });
    h_flex()
        .min_w_0()
        .overflow_hidden()
        .items_center()
        .gap_1p5()
        .text_sm()
        .child(crumb_link(
            "breadcrumb-root",
            tree.name(root).to_owned(),
            tree.hold(root),
            state.clone(),
            px(140.),
            cx,
        ))
        .child(crumb_separator(cx))
        .child(overflow)
        .child(crumb_separator(cx))
        .child(crumb_link(
            "breadcrumb-parent",
            tree.name(parent).to_owned(),
            tree.hold(parent),
            state.clone(),
            px(160.),
            cx,
        ))
        .child(crumb_separator(cx))
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_color(cx.theme().foreground)
                .child(tree.name(current).to_owned()),
        )
        .into_any_element()
}

/// The path inside the open root, alongside Back and Forward. The current
/// entry is the last crumb and each ancestor opens its directory. Deep paths
/// collapse middle segments into a clickable `…` menu (`root / … / parent / file`).
fn breadcrumbs(
    state: &gpui_kit::Entity<AppState>,
    title: SharedString,
    available_width: Pixels,
    cx: &App,
) -> gpui_kit::AnyElement {
    use gpui_kit::component::breadcrumb::{Breadcrumb, BreadcrumbItem};
    let model = state.read(cx);
    let Some((explorer, id)) = model
        .current_node()
        .filter(|_| !model.shows_gallery() && !model.shows_search() && !model.shows_compare())
    else {
        return title.into_any_element();
    };
    let tree = explorer.tree();
    let mut ancestors: Vec<_> = std::iter::successors(Some(id), |id| tree.parent(*id))
        .take_while(|id| *id != NodeId::ROOT)
        .collect();
    if ancestors.len() <= 1 {
        return title.into_any_element();
    }
    ancestors.reverse();
    let names: Vec<&str> = ancestors.iter().map(|&n| tree.name(n)).collect();
    if should_collapse_breadcrumbs(&names, available_width.as_f32()) {
        return collapsed_breadcrumbs(state, tree, &ancestors, cx);
    }
    let items = ancestors.into_iter().map(|ancestor| {
        let item = BreadcrumbItem::new(tree.name(ancestor).to_owned())
            .min_w_0()
            .truncate();
        if ancestor == id {
            return item;
        }
        let (state, node) = (state.clone(), tree.hold(ancestor));
        item.on_click(move |_, _, cx| {
            state.update(cx, |state, cx| state.navigate(node, cx));
        })
    });
    Breadcrumb::new()
        .min_w_0()
        .overflow_hidden()
        .children(items)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::should_collapse_breadcrumbs;
    use crate::update::{How, install_label};

    #[test]
    fn the_update_button_says_how_the_update_installs() {
        assert_eq!(install_label(How::Restart), "Restart to Update");
        assert_eq!(install_label(How::Install), "Install Update");
    }

    #[test]
    fn deep_or_crowded_breadcrumbs_collapse_middle_segments() {
        assert!(!should_collapse_breadcrumbs(&["root", "file.rs"], 200.));
        assert!(!should_collapse_breadcrumbs(
            &["root", "src", "file.rs"],
            200.
        ));
        assert!(should_collapse_breadcrumbs(
            &["root", "a", "b", "c", "file.rs"],
            1200.
        ));
        assert!(!should_collapse_breadcrumbs(
            &["root", "src", "ui", "a.rs"],
            400.
        ));
        assert!(should_collapse_breadcrumbs(
            &[
                "project",
                "very-long-intermediate-directory",
                "sub",
                "file.rs"
            ],
            240.
        ));
    }
}

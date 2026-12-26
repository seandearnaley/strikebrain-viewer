use gpui_kit::test::{TestEventExt as _, TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{AnyWindowHandle, AppContext as _, MouseButton, Role, TestAppContext};
use viewer::Launch;
use viewer::keys::{AppearanceDark, AppearanceLight};

use crate::{click, clipboard, dispatch, folder, node, open_app, press, row};

const FLOWCHART_SOURCE: &str = "flowchart LR\n    Client[Desktop App] --> Router{API Router}\n    Router --> Engine[Rust Engine]\n    Router --> Cache[(SQLite)]";

const DOC_WITH_DIAGRAM: &str = "# Architecture\n\nOverview before the diagram.\n\n```mermaid\nflowchart LR\n    Client[Desktop App] --> Router{API Router}\n    Router --> Engine[Rust Engine]\n    Router --> Cache[(SQLite)]\n```\n\n```rust\nfn untouched() -> usize { 42 }\n```\n\nClosing paragraph.\n";

const DOC_WITH_INVALID_DIAGRAM: &str =
    "# Broken\n\n```mermaid\nflowchart LR\n    A[Unclosed -->\n```\n";

const DOC_WITH_DUPLICATE_DIAGRAMS: &str = "# Duplicates\n\n```mermaid\nflowchart LR\n    A[Alpha] --> B[Beta]\n```\n\n```mermaid\nflowchart LR\n    A[Alpha] --> B[Beta]\n```\n";

fn settle(cx: &mut TestAppContext, handle: AnyWindowHandle) {
    for _ in 0..4 {
        cx.update_window(handle, |_, window, cx| window.render_frame(cx))
            .expect("render frame");
        cx.run_until_parked();
    }
}

fn click_label(cx: &mut TestAppContext, handle: AnyWindowHandle, label: &str) {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let pos = window.find_by_label(label).bounds().center();
        window.pointer_down(pos, MouseButton::Left, cx);
        window.pointer_up(pos, MouseButton::Left, cx);
    })
    .expect("click element by label");
    cx.run_until_parked();
    settle(cx, handle);
}

#[gpui_kit::test]
fn inline_mermaid_renders_toggles_source_copies_and_expands(cx: &mut TestAppContext) {
    let dir = folder(&[("arch.md", DOC_WITH_DIAGRAM)]);
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    let file = node(cx, &view, "arch.md");
    click(cx, handle, row(file));
    settle(cx, handle);

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let img = window.find_by_label("Flowchart diagram");
        assert_eq!(img.role(), Some(Role::Image));
        assert!(img.bounds().size.width > gpui_kit::px(40.));
        assert!(img.bounds().size.height > gpui_kit::px(20.));
        assert!(window.try_find_by_label("Mermaid source").is_none());
    })
    .expect("verify rendered diagram");

    click_label(cx, handle, "Show Mermaid source");
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find_by_label("Mermaid source").is_some());
        assert!(window.try_find_by_label("Flowchart diagram").is_none());
    })
    .expect("verify source view");

    click_label(cx, handle, "Show rendered diagram");
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find_by_label("Flowchart diagram").is_some());
        assert!(window.try_find_by_label("Mermaid source").is_none());
    })
    .expect("verify diagram restored");

    click_label(cx, handle, "Copy Mermaid source");
    assert_eq!(clipboard(cx).as_deref(), Some(FLOWCHART_SOURCE));

    click_label(cx, handle, "Expand diagram");
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("mermaid-inspector").is_some());
        assert!(window.try_find("mermaid-zoom-in").is_some());
        assert!(window.try_find("mermaid-zoom-out").is_some());
        assert!(window.try_find("mermaid-zoom-fit").is_some());
    })
    .expect("verify expand inspector opened");

    click(cx, handle, "mermaid-zoom-in");
    settle(cx, handle);
    click(cx, handle, "mermaid-zoom-fit");
    settle(cx, handle);

    click(cx, handle, "mermaid-inspector-done");
    settle(cx, handle);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("mermaid-inspector").is_none());
    })
    .expect("verify inspector closed");
}

#[gpui_kit::test]
fn invalid_mermaid_shows_error_banner_and_raw_source(cx: &mut TestAppContext) {
    let dir = folder(&[("broken.md", DOC_WITH_INVALID_DIAGRAM)]);
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    let file = node(cx, &view, "broken.md");
    click(cx, handle, row(file));
    settle(cx, handle);

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let alerts = window.find_all_by_role(Role::Alert);
        assert!(
            !alerts.is_empty(),
            "expected an inline error alert for broken Mermaid syntax"
        );
        assert!(window.try_find_by_label("Mermaid source").is_some());
        assert!(window.try_find_by_label("Expand diagram").is_none());
        assert!(window.try_find_by_label("Show Mermaid source").is_none());
    })
    .expect("verify error fallback");
}

#[gpui_kit::test]
fn inline_mermaid_rerenders_on_appearance_switch_and_supports_find(cx: &mut TestAppContext) {
    let dir = folder(&[("arch.md", DOC_WITH_DIAGRAM)]);
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    let file = node(cx, &view, "arch.md");
    click(cx, handle, row(file));
    settle(cx, handle);

    dispatch(cx, handle, AppearanceDark);
    settle(cx, handle);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find_by_label("Flowchart diagram").is_some());
    })
    .expect("verify dark mode diagram");

    dispatch(cx, handle, AppearanceLight);
    settle(cx, handle);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find_by_label("Flowchart diagram").is_some());
    })
    .expect("verify light mode diagram");

    click(cx, handle, "stage");
    press(cx, handle, "secondary-f");
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.input("SQLite", cx);
    })
    .expect("type find query");
    settle(cx, handle);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let count = window
            .try_find("stage-find-count")
            .and_then(|el| el.label().map(str::to_owned));
        assert_eq!(count.as_deref(), Some("1 of 1"));
    })
    .expect("verify find matches text inside mermaid block");
}

#[gpui_kit::test]
fn duplicate_mermaid_blocks_toggle_independently(cx: &mut TestAppContext) {
    let dir = folder(&[("dup.md", DOC_WITH_DUPLICATE_DIAGRAMS)]);
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    let file = node(cx, &view, "dup.md");
    click(cx, handle, row(file));
    settle(cx, handle);

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let diagrams = window.find_all_by_label("Flowchart diagram");
        assert_eq!(diagrams.len(), 2);
        let toggles = window.find_all_by_label("Show Mermaid source");
        assert_eq!(toggles.len(), 2);
        let pos = toggles[0].bounds().center();
        window.pointer_down(pos, MouseButton::Left, cx);
        window.pointer_up(pos, MouseButton::Left, cx);
    })
    .expect("toggle first duplicate");
    settle(cx, handle);

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.find_all_by_label("Flowchart diagram").len(), 1);
        assert_eq!(window.find_all_by_label("Mermaid source").len(), 1);
    })
    .expect("verify only first block toggled");
}

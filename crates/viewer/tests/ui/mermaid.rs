use std::time::Duration;

use gpui_kit::test::{TestEventExt as _, TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{AnyWindowHandle, AppContext as _, MouseButton, Role, TestAppContext};
use viewer::keys::{AppearanceDark, AppearanceLight, ZoomIn, ZoomReset};
use viewer::{AudioOutput, Launch, open_quick_window};

use crate::{click, clipboard, dispatch, finish_open, folder, node, open_app, press, row};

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

const SEQUENCE_FILE: &str = "sequenceDiagram\n    participant Client\n    participant Worker\n    Client->>Worker: Render\n    Worker-->>Client: Image\n";

#[gpui_kit::test]
fn standalone_mermaid_file_renders_toggles_zooms_finds_and_presents(cx: &mut TestAppContext) {
    let dir = folder(&[
        ("pipeline.mmd", FLOWCHART_SOURCE),
        ("handshake.mermaid", SEQUENCE_FILE),
    ]);
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    let first = node(cx, &view, "pipeline.mmd");
    click(cx, handle, row(first));
    settle(cx, handle);

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("stage-mermaid").is_some());
        let diagram = window.find("stage-mermaid-diagram");
        assert_eq!(diagram.role(), Some(Role::Image));
        assert_eq!(diagram.label(), Some("Flowchart diagram"));
        assert_eq!(
            window.find("stage-mermaid-family").label(),
            Some("Flowchart")
        );
        let family_bounds = window.find("stage-mermaid-family").bounds();
        let hud_bounds = window.find("stage-mermaid-hud").bounds();
        assert!(
            (f32::from(hud_bounds.center().y - family_bounds.center().y)).abs() < 6.0,
            "standalone Mermaid zoom controls should sit inline in the bottom bar"
        );
    })
    .expect("verify standalone mmd diagram");

    dispatch(cx, handle, ZoomIn);
    settle(cx, handle);
    let zoomed_label = cx
        .update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window
                .find("stage-mermaid-zoom-actual")
                .label()
                .map(str::to_owned)
        })
        .expect("read zoom label");
    assert_ne!(zoomed_label.as_deref(), Some("100%"));
    dispatch(cx, handle, ZoomReset);
    settle(cx, handle);

    click(cx, handle, "stage-as-mermaid-source");
    settle(cx, handle);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("stage-code").is_some());
        assert!(window.try_find("stage-mermaid").is_none());
    })
    .expect("verify source switch button");

    click(cx, handle, "stage");
    press(cx, handle, "t");
    settle(cx, handle);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("stage-mermaid").is_some());
    })
    .expect("verify T shortcut returns to diagram");

    press(cx, handle, "space");
    settle(cx, handle);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("stage-mermaid-diagram").is_some());
        assert!(window.try_find("stage-mermaid-hud").is_none());
    })
    .expect("verify presentation hides HUD");
    press(cx, handle, "escape");
    settle(cx, handle);

    click(cx, handle, "stage");
    press(cx, handle, "secondary-f");
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.input("SQLite", cx);
    })
    .expect("find in standalone mermaid");
    settle(cx, handle);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("stage-code").is_some());
        assert_eq!(window.find("stage-find-count").label(), Some("1 of 1"));
    })
    .expect("verify find switches to source and matches");

    press(cx, handle, "escape");
    settle(cx, handle);
    click(cx, handle, "stage-as-mermaid");
    settle(cx, handle);
    let second = node(cx, &view, "handshake.mermaid");
    click(cx, handle, row(second));
    settle(cx, handle);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(
            window.find("stage-mermaid-family").label(),
            Some("Sequence")
        );
    })
    .expect("verify .mermaid extension renders Sequence diagram");
}

#[gpui_kit::test]
fn invalid_standalone_mermaid_shows_error_and_source_and_gallery_renders_thumbs(
    cx: &mut TestAppContext,
) {
    let dir = folder(&[
        ("good.mmd", FLOWCHART_SOURCE),
        ("bad.mmd", "flowchart LR\n    A[Unclosed -->\n"),
    ]);
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    let root = node(cx, &view, "");
    click(cx, handle, row(root));
    settle(cx, handle);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let images = window.find_all_by_role(Role::Image);
        assert!(
            !images.is_empty(),
            "expected Gallery to render thumbnail image for valid .mmd file"
        );
    })
    .expect("verify gallery thumbnail for valid mmd");

    let bad = node(cx, &view, "bad.mmd");
    click(cx, handle, row(bad));
    settle(cx, handle);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("stage-mermaid-error").is_some());
        assert!(window.try_find("stage-mermaid-hud").is_none());
        let stage_bounds = window.find("stage-mermaid").bounds();
        let src_bounds = window.find_by_label("Mermaid source").bounds();
        assert!(
            (f32::from(stage_bounds.bottom() - src_bounds.bottom())).abs() < 4.0,
            "broken standalone Mermaid source should fill stage height"
        );
    })
    .expect("verify invalid standalone mmd error banner");
}

#[gpui_kit::test]
fn mermaid_inspector_supports_keyboard_zoom_copy_feedback_and_escape(cx: &mut TestAppContext) {
    let dir = folder(&[("arch.md", DOC_WITH_DIAGRAM)]);
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    let file = node(cx, &view, "arch.md");
    click(cx, handle, row(file));
    settle(cx, handle);

    click_label(cx, handle, "Expand diagram");
    let before_width = cx
        .update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.find("mermaid-inspector-diagram").bounds().size.width
        })
        .expect("read initial diagram width");

    dispatch(cx, handle, ZoomIn);
    settle(cx, handle);
    let after_width = cx
        .update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.find("mermaid-inspector-diagram").bounds().size.width
        })
        .expect("read zoomed diagram width");
    assert!(
        after_width > before_width,
        "expected ZoomIn inside Mermaid inspector to enlarge diagram: {before_width:?} -> {after_width:?}"
    );

    dispatch(cx, handle, ZoomReset);
    settle(cx, handle);
    let reset_width = cx
        .update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.find("mermaid-inspector-diagram").bounds().size.width
        })
        .expect("read reset diagram width");
    assert!(
        (f32::from(reset_width - before_width)).abs() < 1.0,
        "expected ZoomReset inside Mermaid inspector to restore fit width: {before_width:?} vs {reset_width:?}"
    );

    click(cx, handle, "mermaid-inspector-copy");
    assert_eq!(clipboard(cx).as_deref(), Some(FLOWCHART_SOURCE));
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(
            window.find("mermaid-inspector-copy").label(),
            Some("Copied")
        );
    })
    .expect("verify copied label");

    cx.executor().advance_clock(Duration::from_millis(1_600));
    settle(cx, handle);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(
            window.find("mermaid-inspector-copy").label(),
            Some("Copy Source")
        );
    })
    .expect("verify copy label resets");

    press(cx, handle, "escape");
    settle(cx, handle);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("mermaid-inspector").is_none());
    })
    .expect("verify escape still closes inspector");
}

#[gpui_kit::test]
fn standalone_mermaid_opens_in_quick_view_with_zoom_and_source_toggle(cx: &mut TestAppContext) {
    let dir = folder(&[("quick.mmd", FLOWCHART_SOURCE)]);
    let path = dir.path().join("quick.mmd");
    cx.update(|cx| {
        gpui_kit::init(cx);
        viewer::init(cx);
    });
    let opening =
        cx.update(|cx| open_quick_window(path, None, AudioOutput::Silent, false, None, cx));
    let (handle, _) = finish_open(cx, opening).expect("open quick window");
    settle(cx, handle);

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("stage-mermaid").is_some());
        assert_eq!(
            window.find("stage-mermaid-diagram").label(),
            Some("Flowchart diagram")
        );
    })
    .expect("verify quick view renders standalone mmd");

    press(cx, handle, "t");
    settle(cx, handle);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("stage-code").is_some());
    })
    .expect("verify T toggles quick view to source");
}

#[gpui_kit::test]
fn a_search_hit_in_the_diagram_on_the_stage_shows_its_source_at_once(cx: &mut TestAppContext) {
    let dir = folder(&[("pipeline.mmd", FLOWCHART_SOURCE)]);
    let store = tempfile::tempdir().unwrap();
    let session = viewer::Session {
        search_dir: Some(store.path().to_owned()),
        ..Default::default()
    };
    let folders = Launch::Folders(vec![dir.path().to_owned()]);
    let (handle, view) = crate::open_app_with_session(cx, folders, session);
    let file = node(cx, &view, "pipeline.mmd");
    click(cx, handle, row(file));
    settle(cx, handle);
    press(cx, handle, "secondary-k");
    crate::type_stage_search(cx, handle, "Cache");
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click(("search-hit", 0_usize), cx);
        window.render_frame(cx);
    })
    .expect("draw between the click and the read");
    cx.run_until_parked();
    let shows_source = cx.update_window(handle, |_, window, _| {
        window.try_find("stage-code").is_some() && window.try_find("stage-mermaid").is_none()
    });
    assert!(shows_source.expect("look without drawing"));
}

#[gpui_kit::test]
fn going_back_to_the_diagram_closes_the_find_bar(cx: &mut TestAppContext) {
    let dir = folder(&[("pipeline.mmd", FLOWCHART_SOURCE)]);
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    let first = node(cx, &view, "pipeline.mmd");
    click(cx, handle, row(first));
    settle(cx, handle);

    click(cx, handle, "stage");
    press(cx, handle, "secondary-f");
    settle(cx, handle);
    let bar = |cx: &mut TestAppContext| {
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.try_find("stage-find-bar").is_some()
        })
        .unwrap()
    };
    assert!(bar(cx));
    click(cx, handle, "stage-as-mermaid");
    settle(cx, handle);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("stage-mermaid").is_some());
    })
    .unwrap();
    assert!(!bar(cx));
}

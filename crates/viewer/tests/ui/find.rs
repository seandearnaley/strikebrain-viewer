//! Context-aware in-file Find (`⌘F` / `Ctrl+F`) across Code, Prose, and
//! Markdown views, plus `⌘⌥F` / `Ctrl+Alt+F` Sidebar Filter routing.

use std::fmt::Write as _;

use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, TestAppContext};
use viewer::Launch;

use crate::{click, folder, is_focused, node, open_app, press, row};

#[gpui_kit::test]
fn command_f_in_code_view_finds_navigates_case_toggles_and_dismisses(cx: &mut TestAppContext) {
    let mut text = String::new();
    for i in 1..=120 {
        match i {
            4 => text.push_str("let first = beacon;\n"),
            55 => text.push_str("let second = BEACON;\n"),
            90 => text.push_str("let third = beacon;\n"),
            115 => text.push_str("let fourth = beacon;\n"),
            _ => {
                writeln!(text, "let v_{i} = {i};").unwrap();
            }
        }
    }
    let dir = folder(&[("long.rs", &text)]);
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    let file = node(cx, &view, "long.rs");
    click(cx, handle, row(file));
    click(cx, handle, "stage");
    assert!(is_focused(cx, handle, "stage"));

    press(cx, handle, "secondary-f");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find("stage-find-bar").visible());
        assert_eq!(w.find("stage-find-input").focused(), Some(true));
        w.input("beacon", cx);
    })
    .unwrap();
    cx.run_until_parked();

    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("stage-find-count").label(), Some("1 of 4"));
    })
    .unwrap();

    // Enter advances through matches and scrolls the code view.
    press(cx, handle, "enter");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("stage-find-count").label(), Some("2 of 4"));
    })
    .unwrap();
    press(cx, handle, "enter");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("stage-find-count").label(), Some("3 of 4"));
    })
    .unwrap();
    assert!(
        cx.update(|cx| view.read(cx).stage_probe(cx).scroll()) > 0.0,
        "jumping to match on line 90 should scroll the code view"
    );

    // Shift+Enter steps backward.
    press(cx, handle, "shift-enter");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("stage-find-count").label(), Some("2 of 4"));
    })
    .unwrap();

    // Case-sensitivity toggle drops the uppercase match and stays anchored at the viewport.
    click(cx, handle, "stage-find-case");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("stage-find-count").label(), Some("2 of 3"));
    })
    .unwrap();

    // With the box cleared there is nothing left to step through.
    let scroll = |cx: &mut TestAppContext| cx.update(|cx| view.read(cx).stage_probe(cx).scroll());
    let before = scroll(cx);
    press(cx, handle, "secondary-a");
    press(cx, handle, "backspace");
    press(cx, handle, "enter");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("stage-find-count").is_none());
    })
    .unwrap();
    assert!((scroll(cx) - before).abs() < f32::EPSILON);

    // Esc closes the floating find bar and returns focus to Stage.
    press(cx, handle, "escape");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("stage-find-bar").is_none());
    })
    .unwrap();
    assert!(is_focused(cx, handle, "stage"));
}

#[gpui_kit::test]
fn command_f_in_markdown_view_finds_and_scrolls_matches(cx: &mut TestAppContext) {
    let mut md = String::from("# Harbor\n\nA warm lantern glows at the pier.\n\n");
    for i in 1..=90 {
        writeln!(md, "Paragraph {i} describing coastal weather.\n").unwrap();
    }
    md.push_str("At midnight the distant lantern guides the boat home.\n");
    let dir = folder(&[("harbor.md", &md)]);
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    let file = node(cx, &view, "harbor.md");
    click(cx, handle, row(file));
    click(cx, handle, "stage");

    press(cx, handle, "secondary-f");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        w.input("lantern", cx);
    })
    .unwrap();
    cx.run_until_parked();

    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("stage-find-count").label(), Some("1 of 2"));
    })
    .unwrap();

    press(cx, handle, "enter");
    for _ in 0..3 {
        cx.update_window(handle, |_, w, cx| w.render_frame(cx))
            .unwrap();
        cx.run_until_parked();
    }
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("stage-find-count").label(), Some("2 of 2"));
    })
    .unwrap();
    assert!(
        cx.update(|cx| view.read(cx).stage_probe(cx).scroll()) > 0.0,
        "jumping to second Markdown match should scroll the document"
    );

    press(cx, handle, "shift-enter");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("stage-find-count").label(), Some("1 of 2"));
    })
    .unwrap();

    press(cx, handle, "escape");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("stage-find-bar").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn a_match_in_markdown_stays_the_current_one_as_the_search_narrows(cx: &mut TestAppContext) {
    let notes = "lamp\n\nlamp\n\nlantern\n\nlamp\n\nlantern at sea\n";
    let dir = folder(&[("notes.md", notes)]);
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    let file = node(cx, &view, "notes.md");
    click(cx, handle, row(file));
    click(cx, handle, "stage");
    press(cx, handle, "secondary-f");
    let count = |cx: &mut TestAppContext| {
        cx.run_until_parked();
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            let count = w.try_find("stage-find-count")?;
            count.label().map(str::to_owned)
        })
        .unwrap()
    };
    let typed = |cx: &mut TestAppContext, text: &str| {
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.input(text, cx);
        })
        .unwrap();
        count(cx)
    };
    assert_eq!(typed(cx, "la").as_deref(), Some("1 of 5"));
    for _ in 0..3 {
        press(cx, handle, "enter");
    }
    assert_eq!(count(cx).as_deref(), Some("4 of 5"));
    assert_eq!(typed(cx, "n").as_deref(), Some("2 of 2"), "the next one");
    press(cx, handle, "backspace");
    assert_eq!(count(cx).as_deref(), Some("5 of 5"), "the same place");
    assert_eq!(typed(cx, "mp").as_deref(), Some("1 of 3"), "from the top");
}

#[gpui_kit::test]
fn shortcut_routing_keeps_sidebar_filter_and_in_file_find_distinct(cx: &mut TestAppContext) {
    let dir = folder(&[("notes.md", "# Notes\n\nhello world\n")]);
    image::RgbImage::from_pixel(16, 16, image::Rgb([10, 120, 200]))
        .save(dir.path().join("photo.png"))
        .unwrap();
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    let notes = node(cx, &view, "notes.md");
    let photo = node(cx, &view, "photo.png");

    // 1. Focus is in the sidebar tree while notes.md is open: ⌘F focuses sidebar filter.
    click(cx, handle, row(notes));
    assert!(is_focused(cx, handle, "tree"));
    press(cx, handle, "secondary-f");
    assert!(is_focused(cx, handle, "filter"));
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("stage-find-bar").is_none());
    })
    .unwrap();

    // 2. Focus is on Stage viewing notes.md: ⌘F opens in-file Find; ⌘⌥F focuses sidebar filter.
    click(cx, handle, "stage");
    press(cx, handle, "secondary-f");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find("stage-find-bar").visible());
        assert_eq!(w.find("stage-find-input").focused(), Some(true));
    })
    .unwrap();
    press(cx, handle, "secondary-alt-f");
    assert!(is_focused(cx, handle, "filter"));

    // 3. Focus is on Stage viewing an image: ⌘F focuses sidebar filter (never in-file Find).
    click(cx, handle, row(photo));
    click(cx, handle, "stage");
    press(cx, handle, "secondary-f");
    assert!(is_focused(cx, handle, "filter"));
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("stage-find-bar").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn stage_search_jump_selects_match_when_reopening_already_displayed_file(cx: &mut TestAppContext) {
    let mut source = String::from("fn header() {}\n");
    for i in 0..80 {
        writeln!(source, "let filler_{i} = {i};").unwrap();
    }
    source.push_str("fn starlight_anchor() {}\n");

    let dir = folder(&[("lib.rs", &source)]);
    let store = tempfile::tempdir().unwrap();
    let (handle, view) = crate::open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_owned()]),
        viewer::Session {
            search_dir: Some(store.path().to_owned()),
            ..Default::default()
        },
    );
    let lib = node(cx, &view, "lib.rs");

    // Open lib.rs first so Stage already holds its unchanged view at scroll 0.
    click(cx, handle, row(lib));
    assert_eq!(cx.update(|cx| view.read(cx).stage_probe(cx).scroll()), 0.0);

    // Search for a token far down in that same file and click the hit to jump to it.
    press(cx, handle, "secondary-k");
    crate::type_stage_search(cx, handle, "starlight_anchor");
    click(cx, handle, ("search-hit", 0usize));

    let jumped = cx.update(|cx| view.read(cx).stage_probe(cx).scroll());
    assert!(
        jumped > 0.0,
        "reopening an already-displayed file from Stage Search must scroll to the matched line"
    );
}

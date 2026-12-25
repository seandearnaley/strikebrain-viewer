//! Checkboxes, the selection bar and the file on the stage.

use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, Modifiers, TestAppContext};
use viewer::keys::SelectAllFiles;
use viewer::{AppState, Launch, StageView};

use crate::stage::{Shown, open_checked, png, position, shown};
use crate::{
    PROJECT, checked, click, current, dispatch, double_click, node, open_app, press, read, row,
    stage_now, tree, write,
};

#[gpui_kit::test]
fn a_mixed_folder_completes_on_click(cx: &mut TestAppContext) {
    let (handle, view) = open_app(cx, tree(PROJECT));
    let docs = node(cx, &view, "docs");
    let (a, b) = (node(cx, &view, "docs/a.md"), node(cx, &view, "docs/b.md"));

    cx.update_window(handle, |_, window, cx| {
        window.within(row(docs)).click("chevron", cx);
        window.within(row(a)).click("check", cx);
        let folder = window.within(row(docs)).find("check");
        assert_eq!(folder.indeterminate(), Some(true));

        window.within(row(docs)).click("check", cx);
        assert_eq!(window.within(row(docs)).find("check").checked(), Some(true));
        assert_eq!(window.within(row(b)).find("check").checked(), Some(true));
        assert_eq!(window.find(row(docs)).checked(), Some(true));
    })
    .unwrap();
}

#[gpui_kit::test]
fn a_fully_checked_folder_clears_on_click(cx: &mut TestAppContext) {
    let (handle, view) = open_app(cx, tree(PROJECT));
    let docs = node(cx, &view, "docs");
    let (a, b) = (node(cx, &view, "docs/a.md"), node(cx, &view, "docs/b.md"));

    cx.update_window(handle, |_, window, cx| {
        window.within(row(docs)).click("chevron", cx);
        window.within(row(docs)).click("check", cx);
        assert_eq!(window.within(row(a)).find("check").checked(), Some(true));
        assert_eq!(window.within(row(b)).find("check").checked(), Some(true));

        window.within(row(docs)).click("check", cx);
        assert_eq!(
            window.within(row(docs)).find("check").checked(),
            Some(false)
        );
        assert_eq!(window.within(row(a)).find("check").checked(), Some(false));
        assert_eq!(window.within(row(b)).find("check").checked(), Some(false));
    })
    .unwrap();
}

#[gpui_kit::test]
fn space_toggles_the_checkbox(cx: &mut TestAppContext) {
    let (handle, view) = open_app(cx, tree(PROJECT));
    let (docs, file2) = (node(cx, &view, "docs"), node(cx, &view, "file2.txt"));

    cx.update_window(handle, |_, window, cx| {
        window.press("space", cx);
        assert_eq!(window.find(row(docs)).checked(), Some(true));
        window.press("space", cx);
        assert_eq!(window.find(row(docs)).checked(), Some(false));

        window.press("down", cx);
        window.press("down", cx);
        window.press("space", cx);
        assert_eq!(window.find(row(file2)).checked(), Some(true));
    })
    .unwrap();
    assert_eq!(stage_now(cx, handle).as_deref(), Some("file2.txt"));
}

#[gpui_kit::test]
fn checking_a_file_shows_it_on_the_stage(cx: &mut TestAppContext) {
    let (handle, view) = open_app(cx, tree(PROJECT));
    let file10 = node(cx, &view, "file10.txt");

    assert_eq!(stage_now(cx, handle), None);

    cx.update_window(handle, |_, window, cx| {
        window.within(row(file10)).click("check", cx);
        assert_eq!(window.find(row(file10)).selected(), Some(true));
    })
    .unwrap();
    assert_eq!(stage_now(cx, handle).as_deref(), Some("file10.txt"));
    assert_eq!(current(cx, &view), Some(file10));
}

#[gpui_kit::test]
fn clicking_a_file_row_shows_it_checked_or_not(cx: &mut TestAppContext) {
    let (handle, view) = open_app(cx, tree(PROJECT));
    let readme = node(cx, &view, "README.md");

    cx.update_window(handle, |_, window, cx| {
        window.click(row(readme), cx);
        assert_eq!(window.find(row(readme)).checked(), Some(false));
        assert_eq!(window.find(row(readme)).selected(), Some(true));
    })
    .unwrap();
    assert_eq!(stage_now(cx, handle).as_deref(), Some("README.md"));
}

#[gpui_kit::test]
fn unchecking_the_current_file_moves_the_stage_to_its_neighbour(cx: &mut TestAppContext) {
    let (handle, view) = open_app(cx, tree(PROJECT));
    let ids = ["file2.txt", "file10.txt", "README.md"].map(|path| node(cx, &view, path));
    let [file2, file10, readme] = ids;

    let check = |cx: &mut TestAppContext, file| {
        cx.update_window(handle, |_, window, cx| {
            window.within(row(file)).click("check", cx);
        })
        .unwrap();
    };
    for file in ids {
        check(cx, file);
    }
    // Three checked files show the gallery (milestone 7); the file on the
    // stage is the one checked last.
    assert_eq!(current(cx, &view), Some(readme));

    // The middle file: the stage moves to the next checked file.
    cx.update_window(handle, |_, window, cx| window.click(row(file10), cx))
        .unwrap();
    assert_eq!(stage_now(cx, handle).as_deref(), Some("file10.txt"));
    check(cx, file10);
    assert_eq!(current(cx, &view), Some(readme));

    // The last file: no next, so the previous one, the only one left.
    check(cx, readme);
    assert_eq!(stage_now(cx, handle).as_deref(), Some("file2.txt"));

    // The only file: the stage empties.
    check(cx, file2);
    assert_eq!(stage_now(cx, handle), None);
}

#[gpui_kit::test]
fn enter_opens_the_focused_folder_and_then_its_child(cx: &mut TestAppContext) {
    let (handle, view) = open_app(cx, tree(PROJECT));
    let docs = node(cx, &view, "docs");
    let first = node(cx, &view, "docs/a.md");
    press(cx, handle, "enter");
    assert_eq!(current(cx, &view), Some(docs));
    assert!(read(cx, &view, |s| {
        let explorer = s.explorer().unwrap();
        explorer.is_open(explorer.tree().node(docs).unwrap())
    }));
    press(cx, handle, "enter");
    assert_eq!(current(cx, &view), Some(first));
    assert_eq!(read(cx, &view, AppState::selected_count), 0);
}

#[gpui_kit::test]
fn a_click_enter_and_a_double_click_open_a_checked_file_the_same_way(cx: &mut TestAppContext) {
    let (handle, view) = open_app(cx, tree(PROJECT));
    let file10 = node(cx, &view, "file10.txt");
    dispatch(cx, handle, SelectAllFiles);
    for how in ["click", "enter", "double-click"] {
        match how {
            "click" => click(cx, handle, row(file10)),
            "enter" => press(cx, handle, "enter"),
            _ => double_click(cx, handle, row(file10)),
        }
        assert_eq!(current(cx, &view), Some(file10), "{how}");
        let shown = read(cx, &view, AppState::stage_view);
        assert_eq!(shown, StageView::File, "{how}");
        let place = read(cx, &view, AppState::position);
        assert_eq!(place, Some((7, 8)), "{how}");
        crate::state(cx, &view).update(cx, AppState::go_back);
        assert!(read(cx, &view, AppState::shows_gallery), "{how}");
    }
}

#[gpui_kit::test]
fn the_selection_bar_counts_checked_files_and_clears_them(cx: &mut TestAppContext) {
    let (handle, view) = open_app(cx, tree(PROJECT));
    let docs = node(cx, &view, "docs");

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("selection-bar").is_none());
        window.within(row(docs)).click("check", cx);
        assert_eq!(window.find("selection-bar").label(), Some("2 selected"));
    })
    .unwrap();

    click(cx, handle, "clear-selection");
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("selection-bar").is_none());
        assert_eq!(window.find(row(docs)).checked(), Some(false));
    })
    .unwrap();
}

#[gpui_kit::test]
fn the_selection_bar_never_covers_a_row_and_never_moves_one(cx: &mut TestAppContext) {
    let names: Vec<String> = (0..200).map(|i| format!("file{i:03}.txt")).collect();
    let paths: Vec<&str> = names.iter().map(String::as_str).collect();
    let (handle, view) = open_app(cx, tree(&paths));
    let (first, last) = (
        node(cx, &view, "file000.txt"),
        node(cx, &view, "file199.txt"),
    );

    let top_before = cx
        .update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.find(row(first)).bounds().top()
        })
        .unwrap();
    press(cx, handle, "space");
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        // Showing the bar moved no row.
        assert_eq!(window.find(row(first)).bounds().top(), top_before);
    })
    .unwrap();

    press(cx, handle, "end");
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let bar = window.find("selection-bar").bounds();
        let last_row = window.find(row(last)).bounds();
        assert!(last_row.bottom() <= bar.top(), "{last_row:?} under {bar:?}");
    })
    .unwrap();
}

#[gpui_kit::test]
fn the_selection_bar_groups_the_digits_of_its_count(cx: &mut TestAppContext) {
    let names: Vec<String> = (0..1_234).map(|i| format!("f{i:04}")).collect();
    let paths: Vec<&str> = names.iter().map(String::as_str).collect();
    let (handle, _) = open_app(cx, tree(&paths));

    dispatch(cx, handle, SelectAllFiles);

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.find("selection-bar").label(), Some("1,234 selected"));
    })
    .unwrap();
}

#[gpui_kit::test]
fn command_click_toggles_rows_and_shift_click_selects_visible_ranges(cx: &mut TestAppContext) {
    let (handle, view) = open_app(cx, tree(PROJECT));
    let docs = node(cx, &view, "docs");
    let a = node(cx, &view, "docs/a.md");
    let b = node(cx, &view, "docs/b.md");
    let file2 = node(cx, &view, "file2.txt");
    let file10 = node(cx, &view, "file10.txt");
    let readme = node(cx, &view, "README.md");

    let secondary = cx.update(|cx| Modifiers::secondary_key(cx));

    // ⌘/Ctrl-click toggles individual files without clearing existing checks.
    cx.update_window(handle, |_, window, cx| {
        window.click_with_modifiers(row(file2), secondary, cx);
        window.click_with_modifiers(row(readme), secondary, cx);
        assert_eq!(window.find(row(file2)).checked(), Some(true));
        assert_eq!(window.find(row(file10)).checked(), Some(false));
        assert_eq!(window.find(row(readme)).checked(), Some(true));
    })
    .unwrap();
    assert_eq!(read(cx, &view, AppState::selected_count), 2);
    assert!(read(cx, &view, AppState::shows_gallery));

    // ⌘/Ctrl-clicking a checked row unchecks it cleanly.
    cx.update_window(handle, |_, window, cx| {
        window.click_with_modifiers(row(readme), secondary, cx);
        assert_eq!(window.find(row(readme)).checked(), Some(false));
        assert_eq!(window.find(row(file2)).checked(), Some(true));
    })
    .unwrap();
    assert_eq!(read(cx, &view, AppState::selected_count), 1);

    // Click an anchor row, then Shift-click to check the entire visible range.
    click(cx, handle, "clear-selection");
    cx.update_window(handle, |_, window, cx| {
        window.click(row(file2), cx);
        window.click_with_modifiers(row(readme), Modifiers::shift(), cx);
        assert_eq!(window.find(row(file2)).checked(), Some(true));
        assert_eq!(window.find(row(file10)).checked(), Some(true));
        assert_eq!(window.find(row(readme)).checked(), Some(true));
    })
    .unwrap();
    assert_eq!(read(cx, &view, AppState::selected_count), 3);

    // Shift-click across an expanded folder checks only visible children inside the range.
    click(cx, handle, "clear-selection");
    cx.update_window(handle, |_, window, cx| {
        window.within(row(docs)).click("chevron", cx);
        window.click(row(docs), cx);
        window.click_with_modifiers(row(a), Modifiers::shift(), cx);
        assert_eq!(window.find(row(a)).checked(), Some(true));
        assert_eq!(window.find(row(b)).checked(), Some(false));
    })
    .unwrap();
    assert_eq!(read(cx, &view, AppState::selected_count), 1);
}

fn stage_check(cx: &mut TestAppContext, handle: AnyWindowHandle) -> Option<bool> {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window
            .try_find("stage-check")
            .map(|check| check.checked() == Some(true))
    })
    .expect("read the stage's checkbox")
}

#[gpui_kit::test]
fn a_key_selects_the_file_on_the_stage_and_stays_on_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    for name in ["a.png", "b.png", "d.png"] {
        write(dir.path(), name, png(64, 48));
    }
    write(dir.path(), "c.txt", "x marks the spot");
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    let root = node(cx, &view, "");
    let first = node(cx, &view, "a.png");
    click(cx, handle, row(root));
    double_click(cx, handle, ("folder-entry", first.index()));

    assert_eq!(stage_check(cx, handle), Some(false));
    press(cx, handle, "x");
    assert_eq!(stage_check(cx, handle), Some(true));
    assert_eq!(shown(cx, handle), Some(Shown::Image("a.png".into())));
    assert_eq!(read(cx, &view, AppState::stage_view), StageView::FolderFile);
    press(cx, handle, "right");
    assert_eq!(shown(cx, handle), Some(Shown::Image("b.png".into())));
    assert_eq!(stage_check(cx, handle), Some(false));
    press(cx, handle, "right");
    assert_eq!(shown(cx, handle), Some(Shown::Code("c.txt".into())));
    click(cx, handle, "stage-code");
    press(cx, handle, "x");
    assert_eq!(stage_check(cx, handle), Some(true));
    press(cx, handle, "right");
    click(cx, handle, "stage-check");
    assert_eq!(checked(cx, &view), ["a.png", "c.txt", "d.png"]);
    press(cx, handle, "left");
    assert_eq!(shown(cx, handle), Some(Shown::Code("c.txt".into())));
    press(cx, handle, "x");
    assert_eq!(stage_check(cx, handle), Some(false));
    assert_eq!(shown(cx, handle), Some(Shown::Code("c.txt".into())));
    assert_eq!(checked(cx, &view), ["a.png", "d.png"]);

    press(cx, handle, "secondary-f");
    press(cx, handle, "x");
    assert_eq!(checked(cx, &view), ["a.png", "d.png"]);
}

#[gpui_kit::test]
fn a_file_unselected_in_the_gallery_stays_until_the_next_one_shows(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    for name in ["a.png", "b.png", "c.png"] {
        write(dir.path(), name, png(64, 48));
    }
    let (handle, view) = open_checked(cx, dir.path());
    press(cx, handle, "right");
    assert_eq!(position(cx, handle).as_deref(), Some("2 / 3"));
    press(cx, handle, "x");
    assert_eq!(shown(cx, handle), Some(Shown::Image("b.png".into())));
    assert_eq!(position(cx, handle), None);
    assert_eq!(stage_check(cx, handle), Some(false));
    press(cx, handle, "x");
    assert_eq!(position(cx, handle).as_deref(), Some("2 / 3"));
    press(cx, handle, "x");
    press(cx, handle, "right");
    assert_eq!(shown(cx, handle), Some(Shown::Image("c.png".into())));
    assert_eq!(position(cx, handle).as_deref(), Some("2 / 2"));
    assert_eq!(checked(cx, &view), ["a.png", "c.png"]);
}

#[gpui_kit::test]
fn the_checkbox_stays_to_select_a_text_file_again(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    for name in ["a.txt", "b.txt"] {
        write(dir.path(), name, name);
    }
    let (handle, view) = open_checked(cx, dir.path());
    assert_eq!(shown(cx, handle), Some(Shown::Code("a.txt".into())));
    click(cx, handle, "stage-check");
    assert_eq!(checked(cx, &view), ["b.txt"]);
    assert_eq!(stage_check(cx, handle), Some(false));
    click(cx, handle, "stage-check");
    assert_eq!(checked(cx, &view), ["a.txt", "b.txt"]);
    assert_eq!(position(cx, handle).as_deref(), Some("1 / 2"));
}

#[gpui_kit::test]
fn a_presentation_shows_the_checkbox_only_once_the_key_is_pressed(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    for name in ["a.png", "b.png"] {
        write(dir.path(), name, png(64, 48));
    }
    let (handle, view) = open_checked(cx, dir.path());
    press(cx, handle, "space");
    assert!(read(cx, &view, AppState::is_presenting));
    assert_eq!(stage_check(cx, handle), None);
    press(cx, handle, "x");
    assert_eq!(stage_check(cx, handle), Some(false));
    press(cx, handle, "x");
    assert_eq!(stage_check(cx, handle), Some(true));
    press(cx, handle, "right");
    assert_eq!(shown(cx, handle), Some(Shown::Image("b.png".into())));
    assert_eq!(stage_check(cx, handle), None);
    press(cx, handle, "x");
    press(cx, handle, "escape");
    assert_eq!(checked(cx, &view), ["a.png"]);
    assert_eq!(stage_check(cx, handle), Some(false));
}

use std::fs;
use std::time::Duration;

use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, ClipboardEntry, ClipboardItem, ElementId, Entity,
    ExternalPaths, InputEvent as _, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Point, TestAppContext, point, px,
};
use viewer::keys::{MoveHere, MoveToTrash, NewFolder, RenameItem};
use viewer::{AppState, AppView, Launch, Session, TrashBackend};

use crate::{
    click, dispatch, folder, node, node_at, open_app_with_session, press, read, refresh, row,
    rows_now, type_query, type_stage_search, under,
};

fn open_with_trash(
    cx: &mut TestAppContext,
    dir: &tempfile::TempDir,
    trash: &tempfile::TempDir,
) -> (AnyWindowHandle, Entity<AppView>) {
    open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_owned()]),
        Session {
            trash_backend: TrashBackend::Directory(trash.path().to_owned()),
            ..Session::default()
        },
    )
}

fn drag_row_onto(
    cx: &mut TestAppContext,
    handle: AnyWindowHandle,
    from: impl Into<ElementId>,
    to: impl Into<ElementId>,
    modifiers: Modifiers,
) -> bool {
    let end = pick_row_up(cx, handle, from, to, modifiers);
    drop_row_at(cx, handle, end, modifiers)
}

fn pick_row_up(
    cx: &mut TestAppContext,
    handle: AnyWindowHandle,
    from: impl Into<ElementId>,
    to: impl Into<ElementId>,
    modifiers: Modifiers,
) -> Point<Pixels> {
    let (from, to) = (from.into(), to.into());
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let start = window.find(from).bounds().center();
        let end = window.find(to).bounds().center();
        window.dispatch_event(
            MouseDownEvent {
                position: start,
                button: MouseButton::Left,
                modifiers,
                click_count: 1,
                first_mouse: false,
            }
            .to_platform_input(),
            cx,
        );
        window.dispatch_event(
            MouseMoveEvent {
                position: point(start.x + px(12.), start.y),
                pressed_button: Some(MouseButton::Left),
                modifiers,
            }
            .to_platform_input(),
            cx,
        );
        end
    })
    .expect("pick the row up")
}

fn drop_row_at(
    cx: &mut TestAppContext,
    handle: AnyWindowHandle,
    end: Point<Pixels>,
    modifiers: Modifiers,
) -> bool {
    let highlighted = cx
        .update_window(handle, |_, window, cx| {
            window.dispatch_event(
                MouseMoveEvent {
                    position: end,
                    pressed_button: Some(MouseButton::Left),
                    modifiers,
                }
                .to_platform_input(),
                cx,
            );
            window.render_frame(cx);
            let highlighted = window.try_find("drop-folder-target").is_some();
            window.dispatch_event(
                MouseUpEvent {
                    position: end,
                    button: MouseButton::Left,
                    modifiers,
                    click_count: 1,
                }
                .to_platform_input(),
                cx,
            );
            window.render_frame(cx);
            highlighted
        })
        .expect("drop the row");
    cx.run_until_parked();
    highlighted
}

#[gpui_kit::test]
fn copy_and_paste_duplicates_in_same_folder_and_pastes_into_subfolder_with_undo(
    cx: &mut TestAppContext,
) {
    let dir = folder(&[("a.txt", "alpha"), ("sub/existing.txt", "e")]);
    let trash = tempfile::tempdir().unwrap();
    let (handle, view) = open_with_trash(cx, &dir, &trash);

    let a = node(cx, &view, "a.txt");
    click(cx, handle, row(a));
    press(cx, handle, "secondary-c");
    press(cx, handle, "secondary-v");

    let dup = dir.path().join("a copy.txt");
    assert_eq!(fs::read_to_string(&dup).unwrap(), "alpha");
    assert!(rows_now(cx, handle).contains(&"a copy.txt".to_owned()));

    press(cx, handle, "secondary-z");
    assert!(!dup.exists());

    let a = node(cx, &view, "a.txt");
    click(cx, handle, row(a));
    press(cx, handle, "secondary-c");
    let sub = node(cx, &view, "sub");
    click(cx, handle, row(sub));
    press(cx, handle, "secondary-v");

    assert_eq!(
        fs::read_to_string(dir.path().join("sub/a.txt")).unwrap(),
        "alpha"
    );
    assert!(dir.path().join("a.txt").exists());
}

#[gpui_kit::test]
fn cut_cancels_on_escape_and_moves_on_paste_with_undo(cx: &mut TestAppContext) {
    let dir = folder(&[("a.txt", "hello"), ("dest/keep.txt", "k")]);
    let trash = tempfile::tempdir().unwrap();
    let (handle, view) = open_with_trash(cx, &dir, &trash);

    let a = node(cx, &view, "a.txt");
    click(cx, handle, row(a));
    press(cx, handle, "secondary-x");
    press(cx, handle, "escape");

    let dest = node(cx, &view, "dest");
    click(cx, handle, row(dest));
    press(cx, handle, "secondary-v");
    assert!(dir.path().join("a.txt").exists());
    assert!(!dir.path().join("dest/a.txt").exists());

    let a = node(cx, &view, "a.txt");
    click(cx, handle, row(a));
    press(cx, handle, "secondary-x");
    let dest = node(cx, &view, "dest");
    click(cx, handle, row(dest));
    press(cx, handle, "secondary-v");

    assert!(!dir.path().join("a.txt").exists());
    assert_eq!(
        fs::read_to_string(dir.path().join("dest/a.txt")).unwrap(),
        "hello"
    );

    press(cx, handle, "secondary-z");
    assert_eq!(
        fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "hello"
    );
    assert!(!dir.path().join("dest/a.txt").exists());
}

#[gpui_kit::test]
fn move_here_and_external_clipboard_paths_paste_cleanly(cx: &mut TestAppContext) {
    let dir = folder(&[("item.txt", "move me"), ("target/x.txt", "x")]);
    let external = folder(&[("from_finder.txt", "external payload")]);
    let trash = tempfile::tempdir().unwrap();
    let (handle, view) = open_with_trash(cx, &dir, &trash);

    let item = node(cx, &view, "item.txt");
    click(cx, handle, row(item));
    press(cx, handle, "secondary-c");
    let target = node(cx, &view, "target");
    click(cx, handle, row(target));
    dispatch(cx, handle, MoveHere);

    assert!(!dir.path().join("item.txt").exists());
    assert_eq!(
        fs::read_to_string(dir.path().join("target/item.txt")).unwrap(),
        "move me"
    );

    let ext_file = explorer::canonical(external.path())
        .unwrap()
        .join("from_finder.txt");
    cx.write_to_clipboard(ClipboardItem::from(ClipboardEntry::ExternalPaths(
        ExternalPaths([ext_file].into_iter().collect()),
    )));
    let target = node(cx, &view, "target");
    click(cx, handle, row(target));
    press(cx, handle, "secondary-v");

    assert_eq!(
        fs::read_to_string(dir.path().join("target/from_finder.txt")).unwrap(),
        "external payload"
    );
}

#[gpui_kit::test]
fn move_to_trash_restores_via_undo_toast_and_never_trashes_top_level_root(cx: &mut TestAppContext) {
    let dir = folder(&[("keep.txt", "k"), ("gone.txt", "g")]);
    let trash = tempfile::tempdir().unwrap();
    let (handle, view) = open_with_trash(cx, &dir, &trash);

    let gone = node(cx, &view, "gone.txt");
    click(cx, handle, row(gone));
    dispatch(cx, handle, MoveToTrash);

    assert!(!dir.path().join("gone.txt").exists());
    assert_eq!(rows_now(cx, handle), under(dir.path(), &["keep.txt"]));

    cx.executor().advance_clock(Duration::from_millis(300));
    cx.run_until_parked();
    click(cx, handle, "file-op-undo");
    assert_eq!(
        fs::read_to_string(dir.path().join("gone.txt")).unwrap(),
        "g"
    );
    assert_eq!(
        rows_now(cx, handle),
        under(dir.path(), &["gone.txt", "keep.txt"])
    );

    let top = node_at(cx, &view, dir.path());
    click(cx, handle, row(top));
    dispatch(cx, handle, MoveToTrash);
    assert!(read(cx, &view, AppState::is_empty));
    assert!(dir.path().exists());
    assert!(dir.path().join("keep.txt").exists());
}

#[gpui_kit::test]
fn trash_unavailable_prompts_for_permanent_delete_confirmation(cx: &mut TestAppContext) {
    let dir = folder(&[("smb.txt", "remote"), ("stay.txt", "s")]);
    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_owned()]),
        Session {
            trash_backend: TrashBackend::Unavailable,
            ..Session::default()
        },
    );

    let smb = node(cx, &view, "smb.txt");
    click(cx, handle, row(smb));
    dispatch(cx, handle, MoveToTrash);

    assert!(dir.path().join("smb.txt").exists());
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let id = window
            .find_by_label("Cancel")
            .path()
            .last()
            .cloned()
            .expect("Cancel button id");
        window.click(id, cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(dir.path().join("smb.txt").exists());

    dispatch(cx, handle, MoveToTrash);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let id = window
            .find_by_label("Delete Permanently")
            .path()
            .last()
            .cloned()
            .expect("Delete Permanently button id");
        window.click(id, cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(!dir.path().join("smb.txt").exists());
    assert!(dir.path().join("stay.txt").exists());
}

#[gpui_kit::test]
fn name_conflict_dialog_resolves_keep_both_and_replace(cx: &mut TestAppContext) {
    let dir = folder(&[("src/a.txt", "new"), ("dst/a.txt", "old")]);
    let trash = tempfile::tempdir().unwrap();
    let (handle, view) = open_with_trash(cx, &dir, &trash);

    let src_dir = node(cx, &view, "src");
    click(cx, handle, row(src_dir));
    press(cx, handle, "right");
    let src_a = node(cx, &view, "src/a.txt");
    click(cx, handle, row(src_a));
    press(cx, handle, "secondary-c");

    let dst_dir = node(cx, &view, "dst");
    click(cx, handle, row(dst_dir));
    press(cx, handle, "secondary-v");

    click(cx, handle, "conflict-keep-both");
    assert_eq!(
        fs::read_to_string(dir.path().join("dst/a.txt")).unwrap(),
        "old"
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("dst/a copy.txt")).unwrap(),
        "new"
    );

    let dst_dir = node(cx, &view, "dst");
    click(cx, handle, row(dst_dir));
    press(cx, handle, "secondary-v");
    click(cx, handle, "conflict-replace");
    assert_eq!(
        fs::read_to_string(dir.path().join("dst/a.txt")).unwrap(),
        "new"
    );
}

#[gpui_kit::test]
fn inline_rename_preserves_extension_cancels_on_escape_and_commits_with_undo(
    cx: &mut TestAppContext,
) {
    let dir = folder(&[("photo.png", "png-bytes")]);
    let trash = tempfile::tempdir().unwrap();
    let (handle, view) = open_with_trash(cx, &dir, &trash);

    let photo = node(cx, &view, "photo.png");
    click(cx, handle, row(photo));
    dispatch(cx, handle, RenameItem);

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("inline-rename-input").visible());
    })
    .unwrap();
    press(cx, handle, "escape");
    assert!(dir.path().join("photo.png").exists());

    dispatch(cx, handle, RenameItem);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.input("hero", cx);
        window.press("space", cx);
        window.input("banner", cx);
        window.press("enter", cx);
    })
    .unwrap();
    cx.run_until_parked();

    assert!(!dir.path().join("photo.png").exists());
    assert_eq!(
        fs::read_to_string(dir.path().join("hero banner.png")).unwrap(),
        "png-bytes"
    );
    assert_eq!(read(cx, &view, AppState::selected_count), 0);

    press(cx, handle, "secondary-z");
    assert_eq!(
        fs::read_to_string(dir.path().join("photo.png")).unwrap(),
        "png-bytes"
    );
}

#[gpui_kit::test]
fn new_folder_creates_unique_folder_and_enters_inline_rename(cx: &mut TestAppContext) {
    let dir = folder(&[("a.txt", "a")]);
    let trash = tempfile::tempdir().unwrap();
    let (handle, _) = open_with_trash(cx, &dir, &trash);

    dispatch(cx, handle, NewFolder);
    assert!(dir.path().join("Untitled Folder").is_dir());

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("inline-rename-input").visible());
        window.input("Exports", cx);
        window.press("enter", cx);
    })
    .unwrap();
    cx.run_until_parked();

    assert!(dir.path().join("Exports").is_dir());
    assert!(!dir.path().join("Untitled Folder").exists());
}

#[gpui_kit::test]
fn what_is_put_in_from_search_goes_beside_the_selected_result(cx: &mut TestAppContext) {
    let dir = folder(&[
        ("shown/x.txt", "x"),
        ("shown/y.txt", "y"),
        ("found/report.txt", "r"),
    ]);
    let trash = tempfile::tempdir().unwrap();
    let (handle, view) = open_with_trash(cx, &dir, &trash);
    let in_folder = |name: &str| dir.path().join(name);
    let shown = node(cx, &view, "shown");
    click(cx, handle, row(shown));
    press(cx, handle, "right");
    let x = node(cx, &view, "shown/x.txt");
    click(cx, handle, row(x));
    press(cx, handle, "secondary-c");

    press(cx, handle, "secondary-k");
    type_stage_search(cx, handle, "report");
    press(cx, handle, "down");
    press(cx, handle, "secondary-v");
    assert!(in_folder("found/x.txt").is_file());
    let y = explorer::canonical(&in_folder("shown/y.txt")).unwrap();
    cx.write_to_clipboard(ClipboardItem::from(ClipboardEntry::ExternalPaths(
        ExternalPaths([y].into_iter().collect()),
    )));
    dispatch(cx, handle, MoveHere);
    assert!(in_folder("found/y.txt").is_file());
    dispatch(cx, handle, NewFolder);
    assert!(in_folder("found/Untitled Folder").is_dir());
}

#[gpui_kit::test]
fn a_search_with_no_result_selected_puts_nothing_in_a_folder(cx: &mut TestAppContext) {
    let dir = folder(&[("shown.txt", "x"), ("found/report.txt", "r")]);
    let trash = tempfile::tempdir().unwrap();
    let (handle, view) = open_with_trash(cx, &dir, &trash);
    let shown = node(cx, &view, "shown.txt");
    click(cx, handle, row(shown));
    press(cx, handle, "secondary-c");

    press(cx, handle, "secondary-k");
    type_stage_search(cx, handle, "report");
    press(cx, handle, "down");
    fs::remove_file(dir.path().join("found/report.txt")).unwrap();
    refresh(cx, &view);
    press(cx, handle, "secondary-v");
    dispatch(cx, handle, NewFolder);
    let names = fs::read_dir(dir.path()).unwrap();
    let mut names: Vec<_> = names.map(|entry| entry.unwrap().file_name()).collect();
    names.sort();
    assert_eq!(names, ["found", "shown.txt"]);
}

#[gpui_kit::test]
fn drag_file_onto_sidebar_folder_moves_and_modifier_drag_copies(cx: &mut TestAppContext) {
    let dir = folder(&[("a.txt", "alpha"), ("b.txt", "beta"), ("dest/k.txt", "k")]);
    let trash = tempfile::tempdir().unwrap();
    let (handle, view) = open_with_trash(cx, &dir, &trash);

    let a = node(cx, &view, "a.txt");
    let dest = node(cx, &view, "dest");
    let highlighted = drag_row_onto(cx, handle, row(a), row(dest), Modifiers::default());
    assert!(highlighted);
    assert!(!dir.path().join("a.txt").exists());
    assert_eq!(
        fs::read_to_string(dir.path().join("dest/a.txt")).unwrap(),
        "alpha"
    );

    let copy_modifiers = if cfg!(target_os = "macos") {
        Modifiers {
            alt: true,
            ..Modifiers::default()
        }
    } else {
        Modifiers {
            control: true,
            ..Modifiers::default()
        }
    };
    let b = node(cx, &view, "b.txt");
    let dest = node(cx, &view, "dest");
    let copy_highlighted = drag_row_onto(cx, handle, row(b), row(dest), copy_modifiers);
    assert!(copy_highlighted);
    assert!(dir.path().join("b.txt").exists());
    assert_eq!(
        fs::read_to_string(dir.path().join("dest/b.txt")).unwrap(),
        "beta"
    );

    let dest = node(cx, &view, "dest");
    let self_drop = drag_row_onto(cx, handle, row(dest), row(dest), Modifiers::default());
    assert!(!self_drop);
}

#[gpui_kit::test]
fn selection_bar_trash_works_and_filter_input_keeps_text_editing_shortcuts(
    cx: &mut TestAppContext,
) {
    let dir = folder(&[("one.txt", "1"), ("two.txt", "2"), ("three.txt", "3")]);
    let trash = tempfile::tempdir().unwrap();
    let (handle, view) = open_with_trash(cx, &dir, &trash);

    for name in ["one.txt", "two.txt"] {
        let item = node(cx, &view, name);
        cx.update_window(handle, |_, window, cx| {
            window.within(row(item)).click("check", cx);
        })
        .unwrap();
    }
    cx.run_until_parked();

    click(cx, handle, "selection-trash");
    assert!(!dir.path().join("one.txt").exists());
    assert!(!dir.path().join("two.txt").exists());
    assert!(dir.path().join("three.txt").exists());

    type_query(cx, handle, "three");
    press(cx, handle, "secondary-z");
    assert!(!dir.path().join("one.txt").exists());

    press(cx, handle, "escape");
    press(cx, handle, "escape");
    press(cx, handle, "secondary-z");
    assert!(dir.path().join("one.txt").exists());
    assert!(dir.path().join("two.txt").exists());
}

#[gpui_kit::test]
fn deleting_folder_in_storage_view_updates_and_undo_restores_cleanly(cx: &mut TestAppContext) {
    let dir = folder(&[
        ("keep.txt", "stay"),
        ("archive/big.bin", "0123456789abcdef0123456789abcdef"),
    ]);
    let trash = tempfile::tempdir().unwrap();
    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_owned()]),
        Session {
            folder_layout: viewer::FolderLayout::Storage,
            trash_backend: TrashBackend::Directory(trash.path().to_owned()),
            ..Session::default()
        },
    );

    let top = node_at(cx, &view, dir.path());
    click(cx, handle, row(top));
    cx.run_until_parked();

    let archive = node(cx, &view, "archive");
    click(cx, handle, row(archive));
    dispatch(cx, handle, MoveToTrash);

    assert!(!dir.path().join("archive").exists());
    assert_eq!(rows_now(cx, handle), under(dir.path(), &["keep.txt"]));

    press(cx, handle, "secondary-z");
    assert!(dir.path().join("archive/big.bin").exists());
    assert_eq!(
        rows_now(cx, handle),
        under(dir.path(), &["archive", "keep.txt"])
    );
}

#[gpui_kit::test]
fn a_stray_enter_never_deletes_permanently(cx: &mut TestAppContext) {
    let dir = folder(&[("smb.txt", "remote")]);
    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_owned()]),
        Session::default(),
    );
    let smb = node(cx, &view, "smb.txt");
    click(cx, handle, row(smb));
    dispatch(cx, handle, MoveToTrash);
    press(cx, handle, "enter");
    assert!(dir.path().join("smb.txt").exists());
}

#[gpui_kit::test]
fn an_undo_that_can_never_work_does_not_block_the_ones_before_it(cx: &mut TestAppContext) {
    let dir = folder(&[("a.txt", "alpha"), ("b.txt", "beta")]);
    let trash = tempfile::tempdir().unwrap();
    let (handle, view) = open_with_trash(cx, &dir, &trash);
    let a = node(cx, &view, "a.txt");
    click(cx, handle, row(a));
    dispatch(cx, handle, RenameItem);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.input("renamed", cx);
        window.press("enter", cx);
    })
    .unwrap();
    cx.run_until_parked();
    let b = node(cx, &view, "b.txt");
    click(cx, handle, row(b));
    dispatch(cx, handle, MoveToTrash);
    fs::remove_file(trash.path().join("b.txt")).unwrap();

    press(cx, handle, "secondary-z");
    assert!(dir.path().join("renamed.txt").exists());
    press(cx, handle, "secondary-z");
    assert_eq!(
        fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "alpha"
    );
}

#[gpui_kit::test]
fn the_undo_button_undoes_what_its_toast_names(cx: &mut TestAppContext) {
    let dir = folder(&[("a.txt", "alpha"), ("b.txt", "beta")]);
    let trash = tempfile::tempdir().unwrap();
    let (handle, view) = open_with_trash(cx, &dir, &trash);
    let a = node(cx, &view, "a.txt");
    click(cx, handle, row(a));
    dispatch(cx, handle, MoveToTrash);
    cx.executor().advance_clock(Duration::from_millis(300));
    cx.run_until_parked();
    let b = node(cx, &view, "b.txt");
    click(cx, handle, row(b));
    dispatch(cx, handle, RenameItem);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.input("later", cx);
        window.press("enter", cx);
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("file-op-undo", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(dir.path().join("a.txt").exists());
    assert!(dir.path().join("later.txt").exists());
}

#[cfg(unix)]
#[gpui_kit::test]
fn a_delete_that_stops_part_way_shows_what_is_left(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = folder(&[("box/a.txt", "a"), ("box/locked/b.txt", "b")]);
    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_owned()]),
        Session::default(),
    );
    let locked = dir.path().join("box/locked");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
    let parent = node(cx, &view, "box");
    click(cx, handle, row(parent));
    press(cx, handle, "right");
    dispatch(cx, handle, MoveToTrash);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let id = window
            .find_by_label("Delete Permanently")
            .path()
            .last()
            .cloned()
            .expect("Delete Permanently button id");
        window.click(id, cx);
    })
    .unwrap();
    cx.run_until_parked();
    let shown = rows_now(cx, handle);
    let left = dir.path().join("box/a.txt").exists();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(shown.contains(&"a.txt".to_owned()), left, "{shown:?}");
}

#[gpui_kit::test]
fn a_cut_that_moved_in_part_can_be_pasted_again(cx: &mut TestAppContext) {
    let dir = folder(&[
        ("a.txt", "alpha"),
        ("b.txt", "beta"),
        ("c.txt", "gamma"),
        ("dest/keep.txt", "k"),
    ]);
    let trash = tempfile::tempdir().unwrap();
    let (handle, view) = open_with_trash(cx, &dir, &trash);
    for name in ["a.txt", "b.txt", "c.txt"] {
        crate::gallery::check(cx, handle, &view, name);
    }
    let first = node(cx, &view, "a.txt");
    click(cx, handle, row(first));
    press(cx, handle, "secondary-x");
    fs::remove_file(dir.path().join("b.txt")).unwrap();
    let dest = node(cx, &view, "dest");
    click(cx, handle, row(dest));
    press(cx, handle, "secondary-v");
    assert!(dir.path().join("dest/a.txt").exists());
    press(cx, handle, "secondary-v");
    assert_eq!(
        fs::read_to_string(dir.path().join("dest/c.txt")).unwrap(),
        "gamma"
    );
}

#[gpui_kit::test]
fn a_rename_that_fails_leaves_the_sound_on_the_stage(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    for name in ["kick.wav", "snare.wav"] {
        crate::audio::write_sample_wav(&dir.path().join(name), 48_000, 400, 62.0, None, None);
    }
    let trash = tempfile::tempdir().unwrap();
    let (handle, view) = open_with_trash(cx, &dir, &trash);
    let kick = node(cx, &view, "kick.wav");
    click(cx, handle, row(kick));
    let shows_player = |cx: &mut TestAppContext| {
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.try_find("audio-waveform").is_some()
        })
        .unwrap()
    };
    assert!(shows_player(cx));
    dispatch(cx, handle, RenameItem);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.input("snare", cx);
        window.press("enter", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(dir.path().join("kick.wav").exists());
    assert!(shows_player(cx));
}

#[gpui_kit::test]
fn a_row_picked_up_before_a_rescan_can_still_be_dropped(cx: &mut TestAppContext) {
    let dir = folder(&[("a.txt", "alpha"), ("dest/k.txt", "k")]);
    let trash = tempfile::tempdir().unwrap();
    let (handle, view) = open_with_trash(cx, &dir, &trash);

    let (a, dest) = (node(cx, &view, "a.txt"), node(cx, &view, "dest"));
    let end = pick_row_up(cx, handle, row(a), row(dest), Modifiers::default());
    refresh(cx, &view);
    assert!(drop_row_at(cx, handle, end, Modifiers::default()));
    assert_eq!(
        fs::read_to_string(dir.path().join("dest/a.txt")).unwrap(),
        "alpha"
    );
}

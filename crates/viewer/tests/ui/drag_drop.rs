//! Drag-and-drop end-to-end UI tests covering `STR-52`, `STR-53`, `STR-56`,
//! `STR-57`, `STR-59`, `STR-60`, and `STR-61`.

use std::path::PathBuf;

use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, ElementId, ExternalPaths, FileDropEvent, InputEvent as _,
    Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point,
    TestAppContext, point, px,
};
use viewer::keys::StartPresenting;
use viewer::{AppState, ExternalDragProbe, Launch, SAVE_DELAY, Session, StateStore};

use crate::{
    click, dispatch, folder, labels, name_of, node, node_at, open_app, open_app_with_session,
    press, read, row, rows_now, type_query, under,
};

fn drop_paths_at(
    cx: &mut TestAppContext,
    handle: AnyWindowHandle,
    paths: Vec<PathBuf>,
    position: Point<Pixels>,
) {
    let paths = ExternalPaths(paths.into_iter().collect());
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.dispatch_event(
            FileDropEvent::Entered { position, paths }.to_platform_input(),
            cx,
        );
        window.render_frame(cx);
        window.dispatch_event(FileDropEvent::Submit { position }.to_platform_input(), cx);
        window.render_frame(cx);
    })
    .expect("window open");
    cx.run_until_parked();
}

/// Starts a drag from the center of `target`, moves outside the window to
/// promote it to an OS drag, and returns the paths handed to the platform.
fn drag_element_out(
    cx: &mut TestAppContext,
    handle: AnyWindowHandle,
    target: impl Into<ElementId>,
) -> Vec<(PathBuf, bool)> {
    let target = target.into();
    cx.update(|cx| cx.set_global(ExternalDragProbe::default()));
    let center = cx
        .update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.find(target).bounds().center()
        })
        .expect("window open");
    cx.update_window(handle, |_, window, cx| {
        window.dispatch_event(
            MouseDownEvent {
                position: center,
                button: MouseButton::Left,
                modifiers: Modifiers::default(),
                click_count: 1,
                first_mouse: false,
            }
            .to_platform_input(),
            cx,
        );
        window.dispatch_event(
            MouseMoveEvent {
                position: point(center.x + px(12.), center.y),
                pressed_button: Some(MouseButton::Left),
                modifiers: Modifiers::default(),
            }
            .to_platform_input(),
            cx,
        );
        window.dispatch_event(
            MouseMoveEvent {
                position: point(px(-2.), center.y),
                pressed_button: Some(MouseButton::Left),
                modifiers: Modifiers::default(),
            }
            .to_platform_input(),
            cx,
        );
        window.dispatch_event(
            MouseUpEvent {
                position: point(px(-2.), center.y),
                button: MouseButton::Left,
                modifiers: Modifiers::default(),
                click_count: 1,
            }
            .to_platform_input(),
            cx,
        );
        window.render_frame(cx);
    })
    .expect("window open");
    cx.run_until_parked();
    cx.update(|cx| cx.global_mut::<ExternalDragProbe>().take())
}

#[gpui_kit::test]
fn a_drop_after_a_key_press_is_not_lost(cx: &mut TestAppContext) {
    let initial = folder(&[("alpha.txt", "a")]);
    let (handle, _) = open_app(cx, Launch::Folders(vec![initial.path().to_owned()]));

    // Press navigation, pane-switch, and filter keys right before dropping with
    // no intervening plain pointer move (STR-56).
    press(cx, handle, "down");
    let first_drop = folder(&[("after_down.txt", "1")]);
    drop_paths_at(
        cx,
        handle,
        vec![first_drop.path().to_owned()],
        point(px(400.), px(200.)),
    );
    assert!(
        rows_now(cx, handle).contains(&name_of(first_drop.path())),
        "drop right after Down arrow must not be lost"
    );

    press(cx, handle, "shift-tab");
    press(cx, handle, "secondary-f");
    let second_drop = folder(&[("after_cmd_f.txt", "2")]);
    drop_paths_at(
        cx,
        handle,
        vec![second_drop.path().to_owned()],
        point(px(400.), px(200.)),
    );
    assert!(
        rows_now(cx, handle).contains(&name_of(second_drop.path())),
        "drop right after Shift-Tab / Cmd+F must not be lost"
    );
}

#[gpui_kit::test]
fn a_folder_dropped_on_the_selection_bar_is_added(cx: &mut TestAppContext) {
    let initial = folder(&[("a.txt", "a"), ("b.txt", "b")]);
    let (handle, view) = open_app(cx, Launch::Folders(vec![initial.path().to_owned()]));
    let a = node(cx, &view, "a.txt");
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.within(row(a)).click("check", cx);
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();

    let bar_center = cx
        .update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            let bar = window.find("selection-bar");
            assert!(bar.visible());
            bar.bounds().center()
        })
        .unwrap();

    let dropped = folder(&[("landed.txt", "ok")]);
    drop_paths_at(cx, handle, vec![dropped.path().to_owned()], bar_center);

    let rows = rows_now(cx, handle);
    assert!(
        rows.contains(&name_of(dropped.path())) && rows.contains(&"landed.txt".to_owned()),
        "folder dropped directly on selection-bar must be added (STR-61): got {rows:?}"
    );
}

#[gpui_kit::test]
fn drop_highlight_shows_during_drag_clears_on_exit_and_hides_while_presenting(
    cx: &mut TestAppContext,
) {
    let initial = folder(&[("a.txt", "hello")]);
    let (handle, view) = open_app(cx, Launch::Folders(vec![initial.path().to_owned()]));
    let dropped = folder(&[("extra.txt", "world")]);
    let pos = point(px(420.), px(220.));

    // Entering with ExternalPaths highlights the window; exiting clears it (STR-59).
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("drop-overlay").is_none());
        let paths = ExternalPaths([dropped.path().to_owned()].into_iter().collect());
        window.dispatch_event(
            FileDropEvent::Entered {
                position: pos,
                paths,
            }
            .to_platform_input(),
            cx,
        );
        window.render_frame(cx);
        assert!(
            window.find("drop-overlay").visible(),
            "drop highlight must appear while an accepted drag hovers"
        );
        window.dispatch_event(FileDropEvent::Exited.to_platform_input(), cx);
        window.render_frame(cx);
        assert!(
            window.try_find("drop-overlay").is_none(),
            "drop highlight must clear when drag exits"
        );
    })
    .unwrap();

    // Open a file and enter presentation: neither highlight nor drop applies.
    let a = node(cx, &view, "a.txt");
    click(cx, handle, row(a));
    dispatch(cx, handle, StartPresenting);
    assert!(read(cx, &view, AppState::is_presenting));

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let paths = ExternalPaths([dropped.path().to_owned()].into_iter().collect());
        window.dispatch_event(
            FileDropEvent::Entered {
                position: pos,
                paths,
            }
            .to_platform_input(),
            cx,
        );
        window.render_frame(cx);
        assert!(
            window.try_find("drop-overlay").is_none(),
            "no drop highlight may show while presenting"
        );
        window.dispatch_event(
            FileDropEvent::Submit { position: pos }.to_platform_input(),
            cx,
        );
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(
        read(cx, &view, |s| s.explorer().unwrap().tree().folders().len()),
        1,
        "drops while presenting must be ignored"
    );
}

#[gpui_kit::test]
fn dropping_a_filtered_out_folder_subfolder_or_file_clears_the_filter_and_shows_it(
    cx: &mut TestAppContext,
) {
    let initial = folder(&[("alpha.txt", "a"), ("nested/gamma.txt", "g")]);
    let (handle, view) = open_app(cx, Launch::Folders(vec![initial.path().to_owned()]));

    // 0. Dropping a file that already matches the active filter keeps the filter intact.
    type_query(cx, handle, "alpha");
    let matching_dir = folder(&[("alpha_match.txt", "still matches")]);
    let matching_file = matching_dir.path().join("alpha_match.txt");
    drop_paths_at(
        cx,
        handle,
        vec![matching_file.clone()],
        point(px(460.), px(220.)),
    );
    assert_eq!(read(cx, &view, |s| s.query().to_owned()), "alpha");
    assert_eq!(
        read(cx, &view, AppState::focus),
        Some(node_at(cx, &view, &matching_file))
    );

    // 1. New folder hidden by filter "alpha" clears filter and takes focus (STR-57).
    let zeta = folder(&[("zeta.txt", "z")]);
    drop_paths_at(
        cx,
        handle,
        vec![zeta.path().to_owned()],
        point(px(460.), px(220.)),
    );
    assert_eq!(read(cx, &view, |s| s.query().to_owned()), "");
    assert!(rows_now(cx, handle).contains(&"zeta.txt".to_owned()));
    assert_eq!(
        read(cx, &view, AppState::focus),
        Some(node_at(cx, &view, zeta.path()))
    );

    // 2. Listed subfolder hidden by filter "alpha" clears filter, opens, and takes focus.
    type_query(cx, handle, "alpha");
    let nested = initial.path().join("nested");
    drop_paths_at(cx, handle, vec![nested.clone()], point(px(460.), px(220.)));
    assert_eq!(read(cx, &view, |s| s.query().to_owned()), "");
    assert!(rows_now(cx, handle).contains(&"nested".to_owned()));
    assert_eq!(
        read(cx, &view, AppState::focus),
        Some(node_at(cx, &view, &nested))
    );

    // 3. Standalone file hidden by filter "alpha" clears filter, shows on stage, and takes focus.
    type_query(cx, handle, "alpha");
    let solo_dir = folder(&[("solo.txt", "solo content")]);
    let solo_file = solo_dir.path().join("solo.txt");
    drop_paths_at(
        cx,
        handle,
        vec![solo_file.clone()],
        point(px(460.), px(220.)),
    );
    assert_eq!(read(cx, &view, |s| s.query().to_owned()), "");
    assert!(rows_now(cx, handle).contains(&"solo.txt".to_owned()));
    assert_eq!(
        read(cx, &view, AppState::focus),
        Some(node_at(cx, &view, &solo_file))
    );
}

#[cfg(target_os = "macos")]
#[gpui_kit::test]
fn a_dropped_finder_alias_opens_its_target_and_a_broken_alias_reports_error(
    cx: &mut TestAppContext,
) {
    use objc2_foundation::{NSString, NSURL, NSURLBookmarkCreationOptions};

    let make_alias = |target: &std::path::Path, alias: &std::path::Path| {
        let target_url = NSURL::fileURLWithPath(&NSString::from_str(target.to_str().unwrap()));
        let alias_url = NSURL::fileURLWithPath(&NSString::from_str(alias.to_str().unwrap()));
        let data = target_url
            .bookmarkDataWithOptions_includingResourceValuesForKeys_relativeToURL_error(
                NSURLBookmarkCreationOptions::SuitableForBookmarkFile,
                None,
                None,
            )
            .expect("create Finder bookmark data");
        NSURL::writeBookmarkData_toURL_options_error(&data, &alias_url, 0)
            .expect("write Finder alias file");
    };

    let target_dir = folder(&[("inside.txt", "from target")]);
    let alias_host = tempfile::tempdir().unwrap();
    let folder_alias = alias_host.path().join("my folder alias");
    make_alias(target_dir.path(), &folder_alias);

    let (handle, view) = open_app(cx, Launch::Empty);
    drop_paths_at(cx, handle, vec![folder_alias], point(px(300.), px(200.)));

    // Dropping the Finder alias adds the resolved folder, not the alias file itself (STR-60).
    assert_eq!(
        rows_now(cx, handle),
        under(target_dir.path(), &["inside.txt"])
    );

    // A broken Finder alias whose target was deleted shows an unreadable warning row
    // instead of opening the binary alias bookmark bytes as a regular file.
    let doomed_dir = folder(&[("gone.txt", "bye")]);
    let broken_alias = alias_host.path().join("broken alias");
    make_alias(doomed_dir.path(), &broken_alias);
    drop(doomed_dir);

    drop_paths_at(
        cx,
        handle,
        vec![broken_alias.clone()],
        point(px(300.), px(200.)),
    );
    let broken_node = node_at(cx, &view, &broken_alias);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window
                .within(row(broken_node))
                .try_find("warning")
                .is_some(),
            "broken alias must surface as an unreadable warning row"
        );
    })
    .unwrap();
    let tooltip = read(cx, &view, |s| s.folder_tooltip(broken_node)).unwrap();
    assert!(
        tooltip.contains('\n'),
        "broken alias tooltip must include the OS error: {tooltip}"
    );
}

#[gpui_kit::test]
fn dragging_files_and_folders_out_of_tree_gallery_folder_list_and_search(cx: &mut TestAppContext) {
    let dir = folder(&[
        ("alpha.txt", "alpha note"),
        ("beta.txt", "beta note"),
        ("sub/gamma.txt", "gamma note"),
    ]);
    let root = explorer::canonical(dir.path()).unwrap();
    let (handle, view) = open_app(cx, Launch::Folders(vec![root.clone()]));
    let alpha = node(cx, &view, "alpha.txt");
    let beta = node(cx, &view, "beta.txt");
    let sub = node(cx, &view, "sub");

    // 1. Clicking still selects normally, and unchecked single file & folder drag out cleanly (STR-52).
    click(cx, handle, row(alpha));
    assert_eq!(read(cx, &view, AppState::current), Some(alpha));

    let dragged_file = drag_element_out(cx, handle, row(alpha));
    assert_eq!(dragged_file, vec![(root.join("alpha.txt"), false)]);

    let dragged_folder = drag_element_out(cx, handle, row(sub));
    assert_eq!(dragged_folder, vec![(root.join("sub"), true)]);

    // Dropping an internal drag back on our own window changes nothing.
    let before_folders = read(cx, &view, |s| s.explorer().unwrap().tree().folders().len());
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let from = window.find(row(alpha)).bounds().center();
        window.drag(from, point(px(550.), px(260.)), cx);
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(
        read(cx, &view, |s| s.explorer().unwrap().tree().folders().len()),
        before_folders
    );

    // 2. Checking multiple files makes dragging a checked row OR checked Gallery tile carry all checked items.
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.within(row(alpha)).click("check", cx);
        window.within(row(beta)).click("check", cx);
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
    let expected_multi = vec![
        (root.join("alpha.txt"), false),
        (root.join("beta.txt"), false),
    ];
    assert_eq!(drag_element_out(cx, handle, row(alpha)), expected_multi);
    assert_eq!(
        drag_element_out(cx, handle, ("tile", alpha.index())),
        expected_multi
    );

    // 3. Uncheck and open the folder in Folder Grid, then Folder List: both drag out cleanly.
    cx.update_window(handle, |_, window, cx| {
        window.within(row(alpha)).click("check", cx);
        window.within(row(beta)).click("check", cx);
    })
    .unwrap();
    cx.run_until_parked();
    let top = node_at(cx, &view, &root);
    click(cx, handle, row(top));
    assert_eq!(
        drag_element_out(cx, handle, ("folder-entry", alpha.index())),
        vec![(root.join("alpha.txt"), false)]
    );

    click(cx, handle, "folder-list-view");
    assert_eq!(
        drag_element_out(cx, handle, ("folder-entry", beta.index())),
        vec![(root.join("beta.txt"), false)]
    );

    // 4. Stage Search hits also drag out cleanly.
    press(cx, handle, "secondary-k");
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.input("alpha", cx);
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(
        drag_element_out(cx, handle, ("search-hit", 0usize)),
        vec![(root.join("alpha.txt"), false)]
    );
}

fn drag_folder_above(
    cx: &mut TestAppContext,
    handle: AnyWindowHandle,
    from_id: explorer::NodeId,
    above_id: explorer::NodeId,
) {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let from_center = window.find(row(from_id)).bounds().center();
        let target_bounds = window.find(row(above_id)).bounds();
        let dest = point(target_bounds.center().x, target_bounds.origin.y + px(4.));
        window.dispatch_event(
            MouseDownEvent {
                position: from_center,
                button: MouseButton::Left,
                modifiers: Modifiers::default(),
                click_count: 1,
                first_mouse: false,
            }
            .to_platform_input(),
            cx,
        );
        window.dispatch_event(
            MouseMoveEvent {
                position: point(from_center.x, from_center.y - px(6.)),
                pressed_button: Some(MouseButton::Left),
                modifiers: Modifiers::default(),
            }
            .to_platform_input(),
            cx,
        );
        window.dispatch_event(
            MouseMoveEvent {
                position: dest,
                pressed_button: Some(MouseButton::Left),
                modifiers: Modifiers::default(),
            }
            .to_platform_input(),
            cx,
        );
        window.render_frame(cx);
        assert!(
            window.find("drop-indicator").visible(),
            "insertion line must show while dragging a top-level folder"
        );
        window.dispatch_event(
            MouseUpEvent {
                position: dest,
                button: MouseButton::Left,
                modifiers: Modifiers::default(),
                click_count: 1,
            }
            .to_platform_input(),
            cx,
        );
        window.render_frame(cx);
    })
    .expect("window open");
    cx.run_until_parked();
}

fn folder_names(cx: &mut TestAppContext, view: &gpui_kit::Entity<viewer::AppView>) -> Vec<String> {
    read(cx, view, |s| {
        let tree = s.explorer().expect("explorer open").tree();
        tree.folders().map(|id| tree.name(id).to_owned()).collect()
    })
}

fn assert_saved_and_relaunched_order(
    cx: &mut TestAppContext,
    state_file: PathBuf,
    expected: &[String],
) {
    cx.executor().advance_clock(SAVE_DELAY);
    cx.run_until_parked();
    let saved = StateStore::at(state_file).load().expect("saved state");
    let saved_names: Vec<String> = saved
        .view
        .folders
        .iter()
        .map(|f| name_of(&f.path))
        .collect();
    assert_eq!(saved_names, expected);

    let plan = viewer::plan_launch(Vec::new(), Some(saved));
    let (_relaunch_handle, relaunch_view) = open_app_with_session(
        cx,
        plan.launch,
        Session {
            view: plan.view,
            ..Session::default()
        },
    );
    assert_eq!(folder_names(cx, &relaunch_view), expected);
}

#[gpui_kit::test]
fn reordering_top_level_folders_persists_and_external_drop_inserts_at_line(
    cx: &mut TestAppContext,
) {
    let dir_a = folder(&[("a.txt", "a")]);
    let dir_b = folder(&[("b.txt", "b")]);
    let dir_c = folder(&[("c.txt", "c")]);
    let state_dir = tempfile::tempdir().unwrap();
    let state_file = state_dir.path().join("state.json");

    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![
            dir_a.path().to_owned(),
            dir_b.path().to_owned(),
            dir_c.path().to_owned(),
        ]),
        Session {
            store: Some(StateStore::at(state_file.clone())),
            ..Session::default()
        },
    );

    let (name_a, name_b, name_c) = (
        name_of(dir_a.path()),
        name_of(dir_b.path()),
        name_of(dir_c.path()),
    );
    assert_eq!(
        folder_names(cx, &view),
        vec![name_a.clone(), name_b.clone(), name_c.clone()]
    );

    // Drag top-level folder C above folder A -> indicator appears, drop reorders to [C, A, B] (STR-53).
    let top_a = node_at(cx, &view, dir_a.path());
    let top_c = node_at(cx, &view, dir_c.path());
    drag_folder_above(cx, handle, top_c, top_a);
    let reordered = vec![name_c.clone(), name_a.clone(), name_b.clone()];
    assert_eq!(folder_names(cx, &view), reordered);
    assert_saved_and_relaunched_order(cx, state_file, &reordered);

    // Drop a new folder D between C and A (top edge of row A): D inserts at slot 1 -> [C, D, A, B].
    let dir_d = folder(&[("d.txt", "d")]);
    let name_d = name_of(dir_d.path());
    let top_a = node_at(cx, &view, dir_a.path());
    let between_c_and_a = cx
        .update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            let a_bounds = window.find(row(top_a)).bounds();
            point(a_bounds.center().x, a_bounds.origin.y + px(4.))
        })
        .unwrap();
    drop_paths_at(cx, handle, vec![dir_d.path().to_owned()], between_c_and_a);
    assert_eq!(
        folder_names(cx, &view),
        vec![
            name_c.clone(),
            name_d.clone(),
            name_a.clone(),
            name_b.clone()
        ]
    );

    // Drop a new folder E on the stage (outside the explorer): appends at the end -> [C, D, A, B, E].
    let dir_e = folder(&[("e.txt", "e")]);
    let name_e = name_of(dir_e.path());
    let stage_pos = cx
        .update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.find("stage-pane").bounds().center()
        })
        .unwrap();
    drop_paths_at(cx, handle, vec![dir_e.path().to_owned()], stage_pos);
    assert_eq!(
        folder_names(cx, &view),
        vec![name_c, name_d, name_a, name_b, name_e]
    );
    // Smoke check that rendered labels start with C then D.
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let rendered = labels(window);
        assert_eq!(rendered[0], name_of(dir_c.path()));
    })
    .unwrap();
}

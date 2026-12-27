//! Adding folders: from the command line, the picker and the system, and
//! a folder that cannot be read.

use explorer::HeldNode;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AppContext as _, Entity, ExternalPaths, FileDropEvent, InputEvent as _, TestAppContext, point,
    px,
};
use viewer::{AppState, AppView, Launch};

use crate::{
    fixture_folder, folder, labels, name_of, node, node_at, not_found, open_app, read, row,
    rows_now, stage, under,
};

/// The first top-level folder of the tree on screen.
fn first_folder(cx: &mut TestAppContext, view: &Entity<AppView>) -> HeldNode {
    read(cx, view, |state| {
        let tree = state.explorer().expect("a tree is on screen").tree();
        tree.hold(tree.folders().next().expect("a folder"))
    })
}

#[gpui_kit::test]
fn a_folder_argument_scans_the_folder_and_the_window_keeps_the_apps_name(cx: &mut TestAppContext) {
    let (handle, view) = open_app(cx, Launch::Folders(vec![fixture_folder()]));

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        // The folder is a top-level row, open, as it always is.
        assert_eq!(
            labels(window),
            ["fixture", "nested", "alpha.txt", "beta.md"]
        );
        assert_eq!(window.find("tree").label(), Some("fixture"));
        assert_eq!(window.find_all("size").len(), 4);
    })
    .unwrap();
    // Nothing on the stage: the window takes the app's name.
    let title = cx.update(|cx| view.read(cx).title().cloned());
    assert_eq!(title.as_deref(), Some("Strikebrain Viewer"));
}

#[gpui_kit::test]
fn several_folders_open_in_the_order_given_and_the_title_is_the_apps(cx: &mut TestAppContext) {
    let (b, a) = (folder(&[("b.txt", "b")]), folder(&[("a.txt", "a")]));
    let launch = Launch::Folders(vec![b.path().to_owned(), a.path().to_owned()]);
    let (handle, view) = open_app(cx, launch);
    assert_eq!(
        rows_now(cx, handle),
        [
            name_of(b.path()),
            "b.txt".into(),
            name_of(a.path()),
            "a.txt".into()
        ]
    );
    let title = cx.update(|cx| view.read(cx).title().cloned());
    assert_eq!(title.as_deref(), Some("Strikebrain Viewer"));
    // Each folder row's tooltip is its full path.
    let top = node_at(cx, &view, a.path());
    let tooltip = read(cx, &view, |state| state.folder_tooltip(top));
    let path = explorer::canonical(a.path()).unwrap();
    assert_eq!(tooltip.as_deref(), path.to_str());
    // A file's row has none.
    let file = node(cx, &view, "b.txt");
    assert_eq!(read(cx, &view, |state| state.folder_tooltip(file)), None);
}

#[gpui_kit::test]
fn an_unreadable_folder_is_a_row_with_the_os_error(cx: &mut TestAppContext) {
    let missing = fixture_folder().join("no-such-folder");
    let (handle, view) = open_app(cx, Launch::Folders(vec![missing]));

    let top = first_folder(cx, &view);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(labels(window), ["no-such-folder"]);
        // A warning where the chevron would be; it never opens.
        assert_eq!(window.find(row(top)).expanded(), None);
        assert!(window.within(row(top)).try_find("warning").is_some());
    })
    .unwrap();
    // The tooltip gives the path, where its parent resolves to, and the
    // operating system's message alone, without Rust's error code.
    let tooltip = read(cx, &view, |state| state.folder_tooltip(top)).unwrap();
    let resolved = explorer::canonical(&fixture_folder())
        .unwrap()
        .join("no-such-folder");
    assert_eq!(
        tooltip.as_ref(),
        format!("{}\n{}", resolved.display(), not_found())
    );
}

#[gpui_kit::test]
fn add_folder_and_command_o_show_the_picker_which_adds_several(cx: &mut TestAppContext) {
    let (handle, view) = open_app(cx, Launch::Empty);

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("tree").is_none());
        assert_eq!(stage(window), None);
        assert_eq!(window.find("add-folder").label(), Some("Add Folder"));
        window.click("add-folder", cx);
    })
    .unwrap();
    assert!(cx.did_prompt_for_paths());
    let other = folder(&[("c.txt", "c")]);
    let other_path = other.path().to_owned();
    cx.simulate_path_prompt_response(move |options| {
        assert!(options.directories && !options.files && options.multiple);
        Some(vec![fixture_folder(), other_path])
    });
    cx.run_until_parked();
    assert_eq!(
        rows_now(cx, handle),
        [
            "fixture".to_owned(),
            "nested".into(),
            "alpha.txt".into(),
            "beta.md".into(),
            name_of(other.path()),
            "c.txt".into()
        ]
    );

    // ⌘O adds beside what is open; cancelling the picker adds nothing.
    cx.update_window(handle, |_, window, cx| window.press("secondary-o", cx))
        .unwrap();
    assert!(cx.did_prompt_for_paths());
    cx.simulate_path_prompt_response(|_| None);
    cx.run_until_parked();
    assert_eq!(rows_now(cx, handle).len(), 6);
    // The sidebar footer's button does the same.
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.find("add-folder").label(), Some("Add Folder"));
        window.click("add-folder", cx);
    })
    .unwrap();
    assert!(cx.did_prompt_for_paths());
    cx.simulate_path_prompt_response(|_| None);
    cx.run_until_parked();
    let title = cx.update(|cx| view.read(cx).title().cloned());
    assert_eq!(title.as_deref(), Some("Strikebrain Viewer"));
}

#[gpui_kit::test]
fn a_folder_already_open_or_inside_one_is_not_added_again_but_shown(cx: &mut TestAppContext) {
    let dir = folder(&[("deep/inner/x.txt", "x"), ("top.txt", "t")]);
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    let rows = rows_now(cx, handle);
    assert_eq!(rows, [name_of(dir.path()), "deep".into(), "top.txt".into()]);

    // The same folder by another spelling, and a folder inside it.
    let state = crate::state(cx, &view);
    let inner = dir.path().join("deep/inner");
    state.update(cx, |state, cx| {
        state.open_paths(
            vec![dir.path().join("deep/.."), inner.clone()],
            Vec::new(),
            cx,
        );
    });
    cx.run_until_parked();
    assert_eq!(read(cx, &view, AppState::scans), 1, "nothing scanned again");
    // The inner folder's row opens and takes focus.
    assert_eq!(
        rows_now(cx, handle),
        [
            name_of(dir.path()),
            "deep".into(),
            "inner".into(),
            "top.txt".into()
        ]
    );
    let focus = read(cx, &view, AppState::focus);
    assert_eq!(focus, Some(node_at(cx, &view, &inner)));
}

#[gpui_kit::test]
fn a_folder_added_around_open_folders_takes_them_in(cx: &mut TestAppContext) {
    let dir = folder(&[("one/a.txt", "a"), ("one/b.txt", "b"), ("two/c.txt", "c")]);
    let one = dir.path().join("one");
    let (handle, view) = open_app(cx, Launch::Folders(vec![one.clone()]));
    let a = node(cx, &view, "a.txt");
    cx.update_window(handle, |_, window, cx| {
        window.within(row(a)).click("check", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(read(cx, &view, AppState::selected_count), 1);

    let state = crate::state(cx, &view);
    state.update(cx, |state, cx| {
        state.open_paths(vec![dir.path().to_owned()], Vec::new(), cx);
    });
    cx.run_until_parked();
    // One folder now, holding the other, which stays open, with its check.
    assert_eq!(
        rows_now(cx, handle),
        [
            name_of(dir.path()),
            "one".into(),
            "a.txt".into(),
            "b.txt".into(),
            "two".into()
        ]
    );
    let checked = read(cx, &view, |state| {
        let explorer = state.explorer().unwrap();
        explorer
            .gallery()
            .map(|file| explorer.tree().path(file))
            .collect::<Vec<_>>()
    });
    assert_eq!(checked, [format!("{}/one/a.txt", name_of(dir.path()))]);
    // The one checked file is on the stage, and names the window.
    let title = cx.update(|cx| view.read(cx).title().cloned());
    assert_eq!(title.as_deref(), Some("a.txt"));
}

#[gpui_kit::test]
fn a_folder_dropped_on_the_window_is_added(cx: &mut TestAppContext) {
    let (handle, _) = open_app(cx, Launch::Empty);
    let dropped = folder(&[("c.txt", "c")]);
    let paths = ExternalPaths([dropped.path().to_owned()].into_iter().collect());
    let position = point(px(100.), px(100.));
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let entered = FileDropEvent::Entered { position, paths };
        window.dispatch_event(entered.to_platform_input(), cx);
        window.render_frame(cx);
        window.dispatch_event(FileDropEvent::Submit { position }.to_platform_input(), cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(rows_now(cx, handle), under(dropped.path(), &["c.txt"]));
}

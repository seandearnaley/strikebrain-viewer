//! Right-click context menus across sidebar rows, top-level folders, Stage
//! folder entries (grid and list), and multi-file Gallery tiles.

use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, ElementId, InputEvent as _, Modifiers, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, Role, TestAppContext, point, px,
};
use viewer::keys::{FolderListView, FolderStorageView};
use viewer::{AppState, Launch};

use crate::{
    PROJECT, choose_popup_item, click, clipboard, dispatch, folder, name_of, node, node_at,
    open_app, press, read, row, rows_now, tree, type_query, under, write,
};

const REVEAL: &str = if cfg!(target_os = "macos") {
    "Reveal in Finder"
} else {
    "Show in File Manager"
};

fn right_click(cx: &mut TestAppContext, handle: AnyWindowHandle, id: impl Into<ElementId>) {
    let id = id.into();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.right_click(id, cx);
    })
    .expect("right-click element");
    cx.run_until_parked();
}

fn right_click_point(cx: &mut TestAppContext, handle: AnyWindowHandle, position: Point<Pixels>) {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let modifiers = Modifiers::default();
        let events = [
            MouseMoveEvent {
                position,
                pressed_button: None,
                modifiers,
            }
            .to_platform_input(),
            MouseDownEvent {
                button: MouseButton::Right,
                position,
                modifiers,
                click_count: 1,
                first_mouse: false,
            }
            .to_platform_input(),
            MouseUpEvent {
                button: MouseButton::Right,
                position,
                modifiers,
                click_count: 1,
            }
            .to_platform_input(),
        ];
        for event in events {
            window.dispatch_event(event, cx);
        }
    })
    .expect("right-click point");
    cx.run_until_parked();
}

fn menu_items(cx: &mut TestAppContext, handle: AnyWindowHandle) -> Vec<String> {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window
            .within("popup-menu")
            .find_all_by_role(Role::MenuItem)
            .iter()
            .filter_map(|item| item.label().map(ToOwned::to_owned))
            .collect()
    })
    .expect("read context menu items")
}

#[gpui_kit::test]
fn sidebar_file_subfolder_and_top_level_rows_offer_target_specific_context_menus(
    cx: &mut TestAppContext,
) {
    let dir = folder(&[
        ("docs/a.md", "a"),
        ("src/app/view.rs", "fn main() {}"),
        ("src/main.rs", "fn main() {}"),
        ("README.md", "# hi"),
    ]);
    let root = explorer::canonical(dir.path()).unwrap();
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    let top = node_at(cx, &view, dir.path());
    let src = node(cx, &view, "src");
    let readme = node(cx, &view, "README.md");

    // File row: Open in Default App, Find Similar, Reveal, Copy Path, Select (no Remove or Subtree items).
    right_click(cx, handle, row(readme));
    assert_eq!(
        menu_items(cx, handle),
        [
            "Open in Default App",
            "Find Similar",
            REVEAL,
            "Copy Path",
            "Cut",
            "Copy",
            "Move to…",
            "Rename…",
            "Select",
            "Move to Trash"
        ]
    );
    choose_popup_item(cx, handle, "Copy Path");
    assert_eq!(
        clipboard(cx),
        Some(root.join("README.md").to_string_lossy().into_owned())
    );

    // Selecting from the context menu checks the file cleanly.
    right_click(cx, handle, row(readme));
    choose_popup_item(cx, handle, "Select");
    assert_eq!(read(cx, &view, AppState::selected_count), 1);

    // Subfolder row: Reveal, Copy Path, Select, Expand Subtree, Collapse Subtree.
    right_click(cx, handle, row(src));
    assert_eq!(
        menu_items(cx, handle),
        [
            REVEAL,
            "Copy Path",
            "Cut",
            "Copy",
            "Move to…",
            "Rename…",
            "New Folder",
            "Select",
            "Expand Subtree",
            "Collapse Subtree",
            "Move to Trash"
        ]
    );
    choose_popup_item(cx, handle, "Expand Subtree");
    assert_eq!(
        rows_now(cx, handle),
        under(
            dir.path(),
            &["docs", "src", "app", "view.rs", "main.rs", "README.md"]
        )
    );

    // Collapse Subtree collapses only `src` and its descendants.
    right_click(cx, handle, row(src));
    choose_popup_item(cx, handle, "Collapse Subtree");
    assert_eq!(
        rows_now(cx, handle),
        under(dir.path(), &["docs", "src", "README.md"])
    );

    // Top-level folder row additionally exposes Remove from Sidebar.
    right_click(cx, handle, row(top));
    assert_eq!(
        menu_items(cx, handle),
        [
            REVEAL,
            "Copy Path",
            "Copy",
            "New Folder",
            "Select",
            "Expand Subtree",
            "Collapse Subtree",
            "Remove from Sidebar"
        ]
    );
    choose_popup_item(cx, handle, "Remove from Sidebar");
    assert!(read(cx, &view, AppState::is_empty));
}

#[gpui_kit::test]
fn context_menu_respects_multi_selection_and_dismisses_on_escape(cx: &mut TestAppContext) {
    let dir = folder(&[
        ("docs/a.md", "a"),
        ("file2.txt", "2"),
        ("file10.txt", "10"),
        ("README.md", "readme"),
    ]);
    let root = explorer::canonical(dir.path()).unwrap();
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    let docs = node(cx, &view, "docs");
    let file2 = node(cx, &view, "file2.txt");
    let file10 = node(cx, &view, "file10.txt");
    let readme = node(cx, &view, "README.md");

    for id in [file2, file10, readme] {
        cx.update_window(handle, |_, window, cx| {
            window.within(row(id)).click("check", cx);
        })
        .unwrap();
    }
    assert_eq!(read(cx, &view, AppState::selected_count), 3);

    // Right-clicking an unchecked row targets only that row without clobbering selection.
    right_click(cx, handle, row(docs));
    assert_eq!(
        menu_items(cx, handle),
        [
            REVEAL,
            "Copy Path",
            "Cut",
            "Copy",
            "Move to…",
            "Rename…",
            "New Folder",
            "Select",
            "Expand Subtree",
            "Collapse Subtree",
            "Move to Trash"
        ]
    );
    press(cx, handle, "escape");
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("popup-menu").is_none());
    })
    .unwrap();
    assert_eq!(read(cx, &view, AppState::selected_count), 3);

    // Right-clicking a checked item exposes bulk Copy N Paths and Deselect All.
    right_click(cx, handle, row(file2));
    assert_eq!(
        menu_items(cx, handle),
        [
            "Open in Default App",
            "Find Similar",
            REVEAL,
            "Copy 3 Paths",
            "Cut 3 Items",
            "Copy 3 Items",
            "Compare 3 Items",
            "Move 3 Items to…",
            "Deselect All",
            "Move 3 Items to Trash"
        ]
    );
    choose_popup_item(cx, handle, "Copy 3 Paths");
    let expected = [
        root.join("file2.txt"),
        root.join("file10.txt"),
        root.join("README.md"),
    ]
    .into_iter()
    .map(|p| p.to_string_lossy().into_owned())
    .collect::<Vec<_>>()
    .join("\n");
    assert_eq!(clipboard(cx), Some(expected));

    right_click(cx, handle, row(file10));
    choose_popup_item(cx, handle, "Deselect All");
    assert_eq!(read(cx, &view, AppState::selected_count), 0);
}

#[gpui_kit::test]
fn stage_folder_grid_folder_list_and_gallery_tiles_open_context_menus(cx: &mut TestAppContext) {
    let dir = folder(&[
        ("sub/nested.txt", "nested"),
        ("alpha.txt", "a"),
        ("beta.txt", "b"),
    ]);
    let root = explorer::canonical(dir.path()).unwrap();
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    let top = node_at(cx, &view, dir.path());
    let sub = node(cx, &view, "sub");
    let alpha = node(cx, &view, "alpha.txt");
    let beta = node(cx, &view, "beta.txt");

    // Stage folder grid view: right-clicking a folder tile offers folder actions.
    click(cx, handle, row(top));
    right_click(cx, handle, ("folder-entry", sub.index()));
    assert_eq!(
        menu_items(cx, handle),
        [
            REVEAL,
            "Copy Path",
            "Cut",
            "Copy",
            "Move to…",
            "Rename…",
            "New Folder",
            "Select",
            "Expand Subtree",
            "Collapse Subtree",
            "Move to Trash"
        ]
    );
    choose_popup_item(cx, handle, "Copy Path");
    assert_eq!(
        clipboard(cx),
        Some(root.join("sub").to_string_lossy().into_owned())
    );

    // Stage folder list view: right-clicking a file list row offers file actions.
    dispatch(cx, handle, FolderListView);
    right_click(cx, handle, ("folder-entry", alpha.index()));
    assert_eq!(
        menu_items(cx, handle),
        [
            "Open in Default App",
            "Find Similar",
            REVEAL,
            "Copy Path",
            "Cut",
            "Copy",
            "Move to…",
            "Rename…",
            "Select",
            "Move to Trash"
        ]
    );
    choose_popup_item(cx, handle, "Select");
    assert_eq!(read(cx, &view, AppState::selected_count), 1);

    // Multi-file Gallery: checking a second file switches Stage to Gallery tiles.
    cx.update_window(handle, |_, window, cx| {
        window.within(row(beta)).click("check", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(read(cx, &view, AppState::shows_gallery));

    right_click(cx, handle, ("tile", alpha.index()));
    assert_eq!(
        menu_items(cx, handle),
        [
            "Open in Default App",
            "Find Similar",
            REVEAL,
            "Copy 2 Paths",
            "Cut 2 Items",
            "Copy 2 Items",
            "Compare 2 Items",
            "Move 2 Items to…",
            "Deselect All",
            "Move 2 Items to Trash"
        ]
    );
    choose_popup_item(cx, handle, "Deselect All");
    assert_eq!(read(cx, &view, AppState::selected_count), 0);
}

#[gpui_kit::test]
fn a_storage_entry_lists_file_commands_in_the_trees_order(cx: &mut TestAppContext) {
    let dir = folder(&[("docs/report.txt", "r")]);
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    let docs = node(cx, &view, "docs");
    click(cx, handle, row(docs));
    dispatch(cx, handle, FolderStorageView);
    cx.run_until_parked();
    right_click(cx, handle, ("storage-crumb-current", 1usize));
    assert_eq!(
        menu_items(cx, handle),
        [
            "Open in Default App",
            REVEAL,
            "Copy Path",
            "Cut",
            "Copy",
            "Move to…",
            "Rename…",
            "Move to Trash"
        ]
    );
}

#[gpui_kit::test]
fn in_memory_tree_disables_disk_actions_while_keeping_selection_and_subtree_actions(
    cx: &mut TestAppContext,
) {
    let (handle, view) = open_app(cx, tree(PROJECT));
    let src = node(cx, &view, "src");

    // Clicking a disabled disk action does nothing and leaves the menu open.
    right_click(cx, handle, row(src));
    choose_popup_item(cx, handle, REVEAL);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("popup-menu").is_some());
    })
    .unwrap();
    choose_popup_item(cx, handle, "Expand Subtree");
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("popup-menu").is_none());
    })
    .unwrap();
    assert_eq!(
        rows_now(cx, handle),
        [
            "docs",
            "src",
            "app",
            "view.rs",
            "lib.rs",
            "main.rs",
            "file2.txt",
            "file10.txt",
            "README.md"
        ]
    );
}

fn right_click_tree_void(cx: &mut TestAppContext, handle: AnyWindowHandle) {
    let pos = cx
        .update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            let tree = window.find("tree").bounds();
            let last_bottom = window
                .find_all_by_role(Role::TreeItem)
                .into_iter()
                .filter(gpui_kit::test::ElementSnapshot::visible)
                .map(|item| item.bounds().bottom())
                .fold(tree.top(), Pixels::max);
            let y = (last_bottom + px(24.)).min(tree.bottom() - px(8.));
            assert!(y > last_bottom, "void exists below rows");
            point(tree.center().x, y)
        })
        .expect("compute void below rows");
    right_click_point(cx, handle, pos);
}

#[gpui_kit::test]
fn empty_explorer_and_void_context_menu_add_folders(cx: &mut TestAppContext) {
    let first = folder(&[("sub/nested.txt", "nested"), ("alpha.txt", "a")]);
    let second = folder(&[("beta.txt", "b")]);

    let (handle, _) = open_app(cx, Launch::Empty);
    right_click(cx, handle, "empty-folders");
    assert_eq!(menu_items(cx, handle), ["Add Folder…"]);
    choose_popup_item(cx, handle, "Add Folder…");
    assert!(cx.did_prompt_for_paths());
    let first_path = first.path().to_owned();
    cx.simulate_path_prompt_response(move |_| Some(vec![first_path]));
    cx.run_until_parked();
    assert_eq!(
        rows_now(cx, handle),
        under(first.path(), &["sub", "alpha.txt"])
    );

    right_click_tree_void(cx, handle);
    assert_eq!(
        menu_items(cx, handle),
        [
            "Add Folder…",
            "Expand All",
            "Collapse All",
            "Show Ignored",
            "Refresh"
        ]
    );
    choose_popup_item(cx, handle, "Add Folder…");
    assert!(cx.did_prompt_for_paths());
    let second_path = second.path().to_owned();
    cx.simulate_path_prompt_response(move |_| Some(vec![second_path]));
    cx.run_until_parked();
    let mut both = under(first.path(), &["sub", "alpha.txt"]);
    both.extend([name_of(second.path()), "beta.txt".into()]);
    assert_eq!(rows_now(cx, handle), both);
}

#[gpui_kit::test]
fn explorer_void_context_menu_runs_explorer_commands_and_yields_to_rows(cx: &mut TestAppContext) {
    let first = folder(&[
        (".gitignore", "secret.txt\n"),
        ("secret.txt", "hidden"),
        ("sub/nested.txt", "nested"),
        ("alpha.txt", "a"),
    ]);
    let second = folder(&[("beta.txt", "b")]);
    let (handle, view) = open_app(
        cx,
        Launch::Folders(vec![first.path().to_owned(), second.path().to_owned()]),
    );

    click(cx, handle, "stage");
    right_click_tree_void(cx, handle);
    let ignored_checked = cx
        .update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window
                .within("popup-menu")
                .find_by_label("Show Ignored")
                .checked()
        })
        .unwrap();
    assert_eq!(ignored_checked, Some(false));
    choose_popup_item(cx, handle, "Expand All");
    let mut expanded = under(
        first.path(),
        &["sub", "nested.txt", ".gitignore", "alpha.txt"],
    );
    expanded.extend([name_of(second.path()), "beta.txt".into()]);
    assert_eq!(rows_now(cx, handle), expanded);

    right_click_tree_void(cx, handle);
    choose_popup_item(cx, handle, "Collapse All");
    assert_eq!(
        rows_now(cx, handle),
        [name_of(first.path()), name_of(second.path())]
    );

    right_click_tree_void(cx, handle);
    choose_popup_item(cx, handle, "Show Ignored");
    assert!(read(cx, &view, AppState::shows_ignored));
    right_click_tree_void(cx, handle);
    let ignored_checked = cx
        .update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window
                .within("popup-menu")
                .find_by_label("Show Ignored")
                .checked()
        })
        .unwrap();
    assert_eq!(ignored_checked, Some(true));
    choose_popup_item(cx, handle, "Expand All");
    assert!(rows_now(cx, handle).iter().any(|name| name == "secret.txt"));

    write(second.path(), "fresh.txt", "new");
    right_click_tree_void(cx, handle);
    choose_popup_item(cx, handle, "Refresh");
    assert!(rows_now(cx, handle).iter().any(|name| name == "fresh.txt"));

    let alpha = node(cx, &view, "alpha.txt");
    right_click(cx, handle, row(alpha));
    assert_eq!(
        menu_items(cx, handle).first().map(String::as_str),
        Some("Open in Default App")
    );
    press(cx, handle, "escape");

    type_query(cx, handle, "zzz-no-match");
    right_click(cx, handle, "filter-empty");
    assert_eq!(
        menu_items(cx, handle),
        [
            "Add Folder…",
            "Expand All",
            "Collapse All",
            "Show Ignored",
            "Refresh"
        ]
    );
}

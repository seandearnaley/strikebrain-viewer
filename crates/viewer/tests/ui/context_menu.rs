//! Right-click context menus across sidebar rows, top-level folders, Stage
//! folder entries (grid and list), and multi-file Gallery tiles.

use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, ElementId, Role, TestAppContext};
use viewer::keys::FolderListView;
use viewer::{AppState, Launch};

use crate::{
    PROJECT, choose_popup_item, click, clipboard, dispatch, folder, node, node_at, open_app, press,
    read, row, rows_now, tree, under,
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

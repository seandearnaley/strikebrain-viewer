use std::fs;

use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, ElementId, TestAppContext};
use viewer::keys::{FolderGalleryView, FolderListView, FolderStorageView};
use viewer::{AppState, FolderLayout, Launch, SAVE_DELAY, Session, StateStore, plan_launch};

use super::{click, dispatch, node, open_app_with_session, read, row};

fn make_storage_fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("create storage fixture tempdir");
    fs::create_dir_all(dir.path().join(".git/objects")).expect("create .git/objects");
    fs::write(dir.path().join(".git/objects/pack"), vec![1_u8; 4096]).expect("write .git pack");
    fs::write(dir.path().join(".gitignore"), "target/\n").expect("write .gitignore");
    fs::create_dir_all(dir.path().join("target/debug")).expect("create target/debug");
    fs::write(dir.path().join("target/debug/app.bin"), vec![2_u8; 8192]).expect("write app.bin");
    fs::write(dir.path().join(".env"), vec![3_u8; 1024]).expect("write .env");
    fs::create_dir_all(dir.path().join("src")).expect("create src");
    fs::write(dir.path().join("src/main.rs"), vec![4_u8; 2048]).expect("write main.rs");
    fs::write(dir.path().join("src/lib.rs"), vec![4_u8; 1536]).expect("write lib.rs");
    fs::write(dir.path().join("README.md"), b"# Hello\n").expect("write README.md");
    dir
}

#[gpui_kit::test]
fn storage_view_switches_charts_tables_drills_down_and_persists(cx: &mut TestAppContext) {
    let fixture = make_storage_fixture();
    let state_dir = tempfile::tempdir().unwrap();
    let store = StateStore::at(state_dir.path().join("state.json"));

    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![fixture.path().to_owned()]),
        Session {
            store: Some(store.clone()),
            ..Session::default()
        },
    );
    cx.run_until_parked();

    let root = node(cx, &view, "");
    click(cx, handle, row(root));
    click(cx, handle, "folder-storage-view");
    cx.run_until_parked();

    assert_eq!(
        read(cx, &view, AppState::folder_layout),
        FolderLayout::Storage
    );
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find("folder-storage").visible());
        assert!(w.find("storage-volume").visible());
        assert!(w.find("storage-treemap").visible());
        assert!(w.find("storage-breakdown").visible());
    })
    .unwrap();

    // Switch metric to Logical and verify Pie chart + Free space toggle + Bar chart.
    click(cx, handle, "metric-logical");
    click(cx, handle, "chart-pie");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find("storage-pie").visible());
        assert!(w.find("storage-free-space").visible());
    })
    .unwrap();
    click(cx, handle, "storage-free-space");
    click(cx, handle, "chart-bar");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find("storage-bar").visible());
    })
    .unwrap();

    // Switch to Extensions and Top Files tabs.
    cx.update_window(handle, |_, w, cx| {
        w.within("storage-tabs-wrap")
            .click(ElementId::from(1_usize), cx);
    })
    .unwrap();
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find("storage-extensions").visible());
    })
    .unwrap();
    cx.update_window(handle, |_, w, cx| {
        w.within("storage-tabs-wrap")
            .click(ElementId::from(2_usize), cx);
    })
    .unwrap();
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find("storage-top-files").visible());
    })
    .unwrap();

    // Drill down back to Charts tab and Treemap.
    cx.update_window(handle, |_, w, cx| {
        w.within("storage-tabs-wrap")
            .click(ElementId::from(0_usize), cx);
    })
    .unwrap();
    click(cx, handle, "chart-treemap");
    cx.run_until_parked();
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find("storage-treemap").visible());
    })
    .unwrap();

    // Keyboard actions switch cleanly among all three layouts and persist Storage.
    dispatch(cx, handle, FolderListView);
    assert_eq!(read(cx, &view, AppState::folder_layout), FolderLayout::List);
    dispatch(cx, handle, FolderGalleryView);
    assert_eq!(
        read(cx, &view, AppState::folder_layout),
        FolderLayout::Gallery
    );
    dispatch(cx, handle, FolderStorageView);
    assert_eq!(
        read(cx, &view, AppState::folder_layout),
        FolderLayout::Storage
    );

    cx.executor().advance_clock(SAVE_DELAY);
    cx.run_until_parked();
    let saved = store.load().expect("saved state written");
    let plan = plan_launch(Vec::new(), Some(saved));
    assert_eq!(plan.folder_layout, FolderLayout::Storage);
}

#[gpui_kit::test]
fn switching_folders_clears_previous_storage_report_immediately(cx: &mut TestAppContext) {
    let first = make_storage_fixture();
    let second = tempfile::tempdir().expect("create second fixture tempdir");
    fs::write(second.path().join("other.bin"), vec![7_u8; 4096]).expect("write other.bin");

    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![first.path().to_owned(), second.path().to_owned()]),
        Session::default(),
    );
    cx.run_until_parked();

    let first_root = super::node_at(cx, &view, first.path());
    let second_root = super::node_at(cx, &view, second.path());
    click(cx, handle, row(first_root));
    click(cx, handle, "folder-storage-view");
    cx.run_until_parked();
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find("storage-treemap").visible());
    })
    .unwrap();

    // Immediately after switching to a different top-level folder (before the
    // background scan completes), the old treemap must be cleared instead of
    // remaining on screen under the new folder's title.
    cx.update_window(handle, |_, w, cx| {
        w.click(row(second_root), cx);
        w.render_frame(cx);
        assert!(w.find("storage-scanning").visible());
        assert!(w.try_find("storage-treemap").is_none());
    })
    .unwrap();

    cx.run_until_parked();
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find("storage-treemap").visible());
    })
    .unwrap();
}

#[gpui_kit::test]
fn right_clicking_storage_breakdown_row_opens_context_menu(cx: &mut TestAppContext) {
    let fixture = make_storage_fixture();
    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![fixture.path().to_owned()]),
        Session::default(),
    );
    cx.run_until_parked();

    let root = node(cx, &view, "");
    click(cx, handle, row(root));
    click(cx, handle, "folder-storage-view");
    cx.run_until_parked();

    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        w.within("storage-breakdown")
            .right_click(ElementId::from(("storage-item", 1_usize)), cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, w, cx| {
        const REVEAL: &str = if cfg!(target_os = "macos") {
            "Reveal in Finder"
        } else {
            "Show in File Manager"
        };
        w.render_frame(cx);
        let mut menu = w.within("popup-menu");
        assert!(menu.find_by_label(REVEAL).visible());
        assert!(menu.find_by_label("Open in Default App").visible());
        assert!(menu.find_by_label("Copy Path").visible());
        let copy_id = menu
            .find_by_label("Copy Path")
            .path()
            .last()
            .cloned()
            .expect("Copy Path id");
        menu.click(copy_id, cx);
    })
    .unwrap();
    cx.run_until_parked();
    let copied = cx.read_from_clipboard().and_then(|item| item.text());
    let root_canon = explorer::canonical(fixture.path()).expect("canonical fixture root");
    assert!(copied.is_some_and(|p| p.starts_with(root_canon.to_string_lossy().as_ref())));
}

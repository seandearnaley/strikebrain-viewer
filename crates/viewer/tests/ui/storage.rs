use std::fs;

use explorer::KindFilter;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, ElementId, Role, TestAppContext};
use viewer::keys::{
    ExpandAll, FolderGalleryView, FolderListView, FolderStorageView, NextPane, Refresh,
    StorageFocusNext, StorageOpenFocused, StorageParentFolder,
};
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

/// The labels of a table's rows, top to bottom.
fn rows_of(cx: &mut TestAppContext, handle: AnyWindowHandle, table: &'static str) -> Vec<String> {
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        let mut rows: Vec<_> = w
            .within(table)
            .find_all_by_role(Role::ListItem)
            .iter()
            .map(|row| {
                (
                    row.bounds().top(),
                    row.label().unwrap_or_default().to_owned(),
                )
            })
            .collect();
        rows.sort_by(|a, b| a.0.partial_cmp(&b.0).expect("rows have places"));
        rows.into_iter().map(|(_, label)| label).collect()
    })
    .expect("the window is open")
}

#[gpui_kit::test]
fn storage_view_switches_charts_and_tables_and_persists(cx: &mut TestAppContext) {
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

    // Back to the Charts tab and its treemap.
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

#[gpui_kit::test]
fn drill_down_survives_unrelated_state_changes(cx: &mut TestAppContext) {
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

    // Drill down into the largest subfolder (`target`) via the breakdown list.
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(
            w.find(ElementId::from(("storage-crumb-current", 0_usize)))
                .visible(),
            "root breadcrumb must have non-zero height and be visible"
        );
        assert!(w.try_find("storage-up").is_none());
        let first_dir = w
            .within("storage-breakdown")
            .find_by_label("target")
            .path()
            .last()
            .cloned();
        let click_id = first_dir.unwrap_or_else(|| ElementId::from(("storage-item", 1_usize)));
        w.within("storage-breakdown").click(click_id, cx);
    })
    .unwrap();
    cx.run_until_parked();

    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(
            w.find("storage-up").visible(),
            "parent-up button appears after drilling into a subfolder"
        );
    })
    .unwrap();

    // An unrelated AppState notification must NOT snap Storage back to the
    // sidebar folder.
    dispatch(cx, handle, ExpandAll);
    cx.run_until_parked();
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(
            w.find("storage-up").visible(),
            "drill-down preserved across ExpandAll"
        );
    })
    .unwrap();

    // Clicking parent-up returns cleanly to the root folder.
    click(cx, handle, "storage-up");
    cx.run_until_parked();
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("storage-up").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn dense_folder_shows_others_treemap_tile_and_virtualized_breakdown(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().expect("create dense fixture tempdir");
    for i in 0..40 {
        let sub = dir.path().join(format!("dir_{i:02}"));
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("data.bin"), vec![1_u8; 4096]).unwrap();
    }

    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_owned()]),
        Session::default(),
    );
    cx.run_until_parked();

    let root = node(cx, &view, "");
    click(cx, handle, row(root));
    click(cx, handle, "folder-storage-view");
    cx.run_until_parked();

    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(
            w.find(ElementId::from(("treemap-others", 0_usize)))
                .visible(),
            "area-conserving Others tile renders past the 28-tile cap"
        );
        let built = w
            .within("storage-breakdown")
            .find_all_by_role(Role::ListItem)
            .len();
        assert!((10..40).contains(&built), "{built} of 40 rows built");
    })
    .unwrap();
}

#[gpui_kit::test]
fn storage_follows_the_kind_the_query_and_the_chips(cx: &mut TestAppContext) {
    let fixture = make_storage_fixture();
    fs::create_dir_all(fixture.path().join("media")).unwrap();
    fs::write(fixture.path().join("media/photo.png"), vec![5_u8; 4096]).unwrap();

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

    let shown = |cx: &mut TestAppContext| {
        let pill = cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.find("folder-filter").visible());
            let pill = w.try_find("storage-active-filter");
            pill.map(|pill| pill.label().unwrap_or_default().to_owned())
        });
        let rows = rows_of(cx, handle, "storage-breakdown");
        (pill.expect("the window is open").unwrap_or_default(), rows)
    };
    let filter = |cx: &mut TestAppContext, kind, query: &str| {
        view.update(cx, |v, cx| {
            v.state().update(cx, |s, cx| {
                s.set_kind(kind, cx);
                s.set_query(query, cx);
            });
        });
        cx.run_until_parked();
    };
    let only = |pill: &str, row: &str| (pill.to_owned(), vec![row.to_owned()]);

    click(cx, handle, "metric-logical");
    let everything = shown(cx);
    assert_eq!((everything.0.as_str(), everything.1.len()), ("", 7));
    filter(cx, KindFilter::Images, "");
    assert_eq!(shown(cx), only("Images · 4.0 KB", "media"));
    filter(cx, KindFilter::All, "main");
    assert_eq!(shown(cx), only("\"main\" · 2.0 KB", "src"));
    filter(cx, KindFilter::All, "");
    click(cx, handle, "storage-bucket-ignored");
    assert_eq!(shown(cx), only("Ignored · 8.0 KB", "target"));
    filter(cx, KindFilter::Images, "");
    assert_eq!(shown(cx), ("Ignored · Images · 0 B".to_owned(), vec![]));

    click(cx, handle, "storage-clear-filter");
    assert_eq!(read(cx, &view, AppState::kind), KindFilter::All);
    assert_eq!(read(cx, &view, |s| s.query().to_owned()), "");
    assert_eq!(shown(cx), everything);
}

#[gpui_kit::test]
fn storage_tables_sort_headers_context_menus_and_keyboard_navigation(cx: &mut TestAppContext) {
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

    // Tab into Storage and navigate via keyboard (Down -> Enter drills in -> Backspace goes up).
    dispatch(cx, handle, NextPane);
    dispatch(cx, handle, StorageFocusNext);
    dispatch(cx, handle, StorageOpenFocused);
    cx.run_until_parked();
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find("storage-up").visible());
    })
    .unwrap();
    dispatch(cx, handle, StorageParentFolder);
    cx.run_until_parked();
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("storage-up").is_none());
    })
    .unwrap();

    // Refresh (Cmd+R) rescans cleanly without losing Storage view.
    dispatch(cx, handle, Refresh);
    cx.run_until_parked();
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find("storage-treemap").visible());
    })
    .unwrap();

    // Sortable Extensions headers work and stay rendered.
    cx.update_window(handle, |_, w, cx| {
        w.within("storage-tabs-wrap")
            .click(ElementId::from(1_usize), cx);
    })
    .unwrap();
    cx.run_until_parked();
    click(cx, handle, "storage-ext-sort-files");
    assert_eq!(
        rows_of(cx, handle, "storage-extensions")[..2],
        ["(no ext)", ".rs"]
    );
    click(cx, handle, "storage-ext-sort-name");
    let by_name = ["(no ext)", ".bin", ".md", ".rs"];
    assert_eq!(rows_of(cx, handle, "storage-extensions"), by_name);
    click(cx, handle, "storage-ext-sort-name");
    let mut back = rows_of(cx, handle, "storage-extensions");
    back.reverse();
    assert_eq!(back, by_name);

    // Sortable Top Files headers work and right-clicking a top file includes Find Similar.
    cx.update_window(handle, |_, w, cx| {
        w.within("storage-tabs-wrap")
            .click(ElementId::from(2_usize), cx);
    })
    .unwrap();
    cx.run_until_parked();
    let largest = ["app.bin", "pack", "main.rs", "lib.rs", ".env"];
    click(cx, handle, "storage-top-sort-logical");
    assert_eq!(rows_of(cx, handle, "storage-top-files")[..5], largest);
    click(cx, handle, "storage-top-sort-logical");
    let mut smallest_first = rows_of(cx, handle, "storage-top-files");
    smallest_first.reverse();
    assert_eq!(smallest_first[..5], largest);
    click(cx, handle, "storage-top-sort-allocated");
    assert_eq!(rows_of(cx, handle, "storage-top-files")[0], "app.bin");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        let app_abs = explorer::canonical(fixture.path())
            .expect("canonical fixture")
            .join("target/debug/app.bin");
        let key = {
            use std::hash::{Hash as _, Hasher as _};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            app_abs.hash(&mut h);
            #[expect(
                clippy::cast_possible_truncation,
                reason = "matches stage::render::path_key element id hash"
            )]
            let k = h.finish() as usize;
            k
        };
        w.within("storage-top-files")
            .right_click(ElementId::from(("storage-top-file", key)), cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        let menu = w.within("popup-menu");
        assert!(menu.find_by_label("Find Similar").visible());
        assert!(menu.find_by_label("Open in Viewer").visible());
        assert!(menu.find_by_label("Copy Path").visible());
    })
    .unwrap();
}

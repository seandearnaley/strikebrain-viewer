//! The filter input and the kind control.

use std::cell::RefCell;
use std::rc::Rc;

use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{AppContext as _, ElementId, Role, TestAppContext};
use viewer::AppState;
use viewer::keys::SelectAllFiles;

use crate::{
    PROJECT, dispatch, filter_value, is_focused, node, open_app, press, read, row, rows_now, tree,
    type_query,
};

/// Images, text, and a binary file that is neither.
const MIXED: &[&str] = &[
    "photos/beach.png",
    "photos/notes.md",
    "logo.svg",
    "readme.md",
    "tool.exe",
];

#[gpui_kit::test]
fn typing_a_query_filters_the_rows(cx: &mut TestAppContext) {
    let (handle, _) = open_app(cx, tree(PROJECT));

    type_query(cx, handle, "main");

    assert_eq!(rows_now(cx, handle), ["src", "main.rs"]);
    assert_eq!(filter_value(cx, handle), "main");
}

#[gpui_kit::test]
fn every_include_term_must_match(cx: &mut TestAppContext) {
    let (handle, _) = open_app(cx, tree(PROJECT));

    type_query(cx, handle, "file 2");

    assert_eq!(rows_now(cx, handle), ["file2.txt"]);
}

#[gpui_kit::test]
fn a_minus_term_excludes(cx: &mut TestAppContext) {
    let (handle, _) = open_app(cx, tree(PROJECT));

    type_query(cx, handle, "file -10");

    assert_eq!(rows_now(cx, handle), ["file2.txt"]);
}

#[gpui_kit::test]
fn an_exclude_matching_a_folder_removes_its_subtree(cx: &mut TestAppContext) {
    let (handle, _) = open_app(cx, tree(PROJECT));

    type_query(cx, handle, "-src");

    // src/main.rs and src/app/view.rs do not hold "src", but go with src.
    assert_eq!(
        rows_now(cx, handle),
        [
            "docs",
            "a.md",
            "b.md",
            "file2.txt",
            "file10.txt",
            "README.md"
        ]
    );
}

#[gpui_kit::test]
fn the_filter_finds_a_file_inside_a_closed_folder_and_shows_its_ancestors_open(
    cx: &mut TestAppContext,
) {
    let (handle, view) = open_app(cx, tree(PROJECT));
    let (src, app) = (node(cx, &view, "src"), node(cx, &view, "src/app"));

    type_query(cx, handle, "view");

    assert_eq!(rows_now(cx, handle), ["src", "app", "view.rs"]);
    cx.update_window(handle, |_, window, _| {
        assert_eq!(window.find(row(src)).expanded(), Some(true));
        assert_eq!(window.find(row(app)).expanded(), Some(true));
    })
    .unwrap();
}

#[gpui_kit::test]
fn clearing_the_query_restores_the_previous_expansion(cx: &mut TestAppContext) {
    let (handle, view) = open_app(cx, tree(PROJECT));
    let docs = node(cx, &view, "docs");
    cx.update_window(handle, |_, window, cx| {
        window.within(row(docs)).click("chevron", cx);
    })
    .unwrap();

    type_query(cx, handle, "view");
    assert_eq!(rows_now(cx, handle), ["src", "app", "view.rs"]);

    // The input's clear button.
    cx.update_window(handle, |_, window, cx| {
        window.within("filter").click("clean", cx);
    })
    .unwrap();
    cx.run_until_parked();

    assert_eq!(filter_value(cx, handle), "");
    assert_eq!(
        rows_now(cx, handle),
        [
            "docs",
            "a.md",
            "b.md",
            "src",
            "file2.txt",
            "file10.txt",
            "README.md"
        ]
    );
}

#[gpui_kit::test]
fn collapsing_a_revealed_folder_lasts_until_the_query_changes(cx: &mut TestAppContext) {
    let (handle, view) = open_app(cx, tree(PROJECT));
    let app = node(cx, &view, "src/app");

    type_query(cx, handle, "vie");
    cx.update_window(handle, |_, window, cx| {
        window.within(row(app)).click("chevron", cx);
    })
    .unwrap();
    assert_eq!(rows_now(cx, handle), ["src", "app"]);

    type_query(cx, handle, "w");
    assert_eq!(filter_value(cx, handle), "view");
    assert_eq!(rows_now(cx, handle), ["src", "app", "view.rs"]);
}

#[gpui_kit::test]
fn the_kind_control_shows_only_images_or_only_text(cx: &mut TestAppContext) {
    let (handle, _) = open_app(cx, tree(MIXED));
    let segment = |ix: usize| ElementId::from(ix);

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.find_by_label("All").selected(), Some(true));
        window.within("kind").click(segment(1), cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(rows_now(cx, handle), ["photos", "beach.png", "logo.svg"]);

    cx.update_window(handle, |_, window, cx| {
        assert_eq!(window.find_by_label("Images").selected(), Some(true));
        window.within("kind").click(segment(4), cx);
    })
    .unwrap();
    cx.run_until_parked();
    // The executable is neither an image nor text.
    assert_eq!(rows_now(cx, handle), ["photos", "notes.md", "readme.md"]);

    cx.update_window(handle, |_, window, cx| {
        window.within("kind").click(segment(0), cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(
        rows_now(cx, handle),
        ["photos", "logo.svg", "readme.md", "tool.exe"]
    );
}

#[gpui_kit::test]
fn a_click_on_a_kind_keeps_keyboard_focus_in_the_tree(cx: &mut TestAppContext) {
    let (handle, view) = open_app(cx, tree(MIXED));
    let notes = node(cx, &view, "photos/notes.md");

    cx.update_window(handle, |_, window, cx| {
        window.within("kind").click(ElementId::from(4usize), cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(is_focused(cx, handle, "tree"));

    // Space reaches the tree: the focus row, photos, checks what Text shows.
    press(cx, handle, "space");
    assert_eq!(read(cx, &view, AppState::selected_count), 1);
    assert!(read(cx, &view, |state| {
        let explorer = state.explorer().unwrap();
        explorer.is_selected(explorer.tree().node(notes).unwrap())
    }));
}

#[gpui_kit::test]
fn select_all_under_a_filter_selects_only_matches(cx: &mut TestAppContext) {
    let (handle, view) = open_app(cx, tree(PROJECT));

    type_query(cx, handle, "main");
    dispatch(cx, handle, SelectAllFiles);
    press(cx, handle, "escape");

    assert_eq!(read(cx, &view, AppState::selected_count), 1);
    let main = node(cx, &view, "src/main.rs");
    assert!(read(cx, &view, |state| {
        let explorer = state.explorer().unwrap();
        explorer.is_selected(explorer.tree().node(main).unwrap())
    }));
}

#[gpui_kit::test]
fn unchecking_a_folder_under_a_filter_clears_hidden_files_too(cx: &mut TestAppContext) {
    let (handle, view) = open_app(cx, tree(PROJECT));
    let docs = node(cx, &view, "docs");
    cx.update_window(handle, |_, window, cx| {
        window.within(row(docs)).click("check", cx);
    })
    .unwrap();
    assert_eq!(read(cx, &view, AppState::selected_count), 2);

    type_query(cx, handle, "a.md");
    assert_eq!(rows_now(cx, handle), ["docs", "a.md"]);
    cx.update_window(handle, |_, window, cx| {
        // b.md is hidden, so docs counts only a.md: fully checked.
        assert_eq!(window.find(row(docs)).checked(), Some(true));
        window.within(row(docs)).click("check", cx);
    })
    .unwrap();
    press(cx, handle, "escape");

    assert_eq!(read(cx, &view, AppState::selected_count), 0);
}

#[gpui_kit::test]
fn a_stale_query_never_lands(cx: &mut TestAppContext) {
    let (handle, view) = open_app(cx, tree(PROJECT));
    // The rows each time the state changes.
    let seen: Rc<RefCell<Vec<Vec<String>>>> = Rc::default();
    let log = Rc::clone(&seen);
    let state = cx.update(|cx| view.read(cx).state().clone());
    let _observe = cx.update(|cx| {
        cx.observe(&state, move |state, cx| {
            let state = state.read(cx);
            let explorer = state.explorer().unwrap();
            let names = explorer
                .rows()
                .iter()
                .map(|&id| explorer.tree().name(id).to_owned())
                .collect();
            log.borrow_mut().push(names);
        })
    });

    // Two keystrokes, two filter jobs, and no job runs before both are
    // typed: "a", then "ap".
    cx.update_window(handle, |_, window, cx| {
        window.click("filter", cx);
        window.input("a", cx);
    })
    .unwrap();
    assert_eq!(read(cx, &view, |state| state.query().to_owned()), "a");
    cx.update_window(handle, |_, window, cx| window.input("p", cx))
        .unwrap();
    assert_eq!(read(cx, &view, |state| state.query().to_owned()), "ap");
    cx.run_until_parked();

    let only_ap = vec!["src".to_owned(), "app".to_owned(), "view.rs".to_owned()];
    assert_eq!(rows_now(cx, handle), only_ap);
    // "a" alone matches docs and a.md as well; no state ever showed it.
    assert!(!seen.borrow().is_empty());
    assert!(seen.borrow().iter().all(|rows| *rows == only_ap));
}

#[gpui_kit::test]
fn filtering_by_folder_name_reveals_its_contents_in_the_tree_and_on_the_stage(
    cx: &mut TestAppContext,
) {
    let (handle, view) = open_app(cx, tree(PROJECT));
    let (src, app, view_rs) = (
        node(cx, &view, "src"),
        node(cx, &view, "src/app"),
        node(cx, &view, "src/app/view.rs"),
    );

    type_query(cx, handle, "src");

    assert_eq!(
        rows_now(cx, handle),
        ["src", "app", "view.rs", "lib.rs", "main.rs"]
    );
    cx.update_window(handle, |_, window, _| {
        assert_eq!(window.find(row(src)).expanded(), Some(true));
        assert_eq!(window.find(row(app)).expanded(), Some(true));
    })
    .unwrap();
    // Clicking the matched folder opens its matching children on the Stage.
    crate::click(cx, handle, row(src));
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find(("folder-entry", app.index())).visible());
    })
    .unwrap();

    // Multi-term folder + descendant query narrows to the matching subtree file.
    type_query(cx, handle, " view");
    assert_eq!(rows_now(cx, handle), ["src", "app", "view.rs"]);
    crate::click(cx, handle, row(app));
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find(("folder-entry", view_rs.index())).visible());
    })
    .unwrap();
}

#[gpui_kit::test]
fn no_rows_after_filtering_say_so_and_offer_to_clear_it(cx: &mut TestAppContext) {
    let (handle, _) = open_app(cx, tree(PROJECT));

    type_query(cx, handle, "nothing-matches");

    assert_eq!(rows_now(cx, handle), Vec::<String>::new());
    cx.update_window(handle, |_, window, _| {
        assert!(window.find("tree").visible());
        assert!(window.find("filter-empty").visible());
        assert!(window.find("clear-filter").visible());
        assert!(window.find_all_by_role(Role::TreeItem).is_empty());
        assert!(window.find_all_by_role(Role::Label).is_empty());
    })
    .unwrap();

    // Clicking Clear filter restores all rows and clears the filter input.
    crate::click(cx, handle, "clear-filter");
    assert_eq!(filter_value(cx, handle), "");
    assert_eq!(
        rows_now(cx, handle),
        ["docs", "src", "file2.txt", "file10.txt", "README.md"]
    );
}

#[gpui_kit::test]
fn clicking_clear_filter_shows_no_focus_ring(cx: &mut TestAppContext) {
    let (handle, _) = open_app(cx, tree(PROJECT));
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.within("kind").click(ElementId::from(1usize), cx);
    })
    .unwrap();
    cx.run_until_parked();
    crate::click(cx, handle, "clear-filter");
    assert!(is_focused(cx, handle, "tree"));
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("filter-empty").is_none());
        assert!(window.try_find("ring").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn stage_search_keeps_sidebar_filter_independent_and_never_touches_storage_until_download(
    cx: &mut TestAppContext,
) {
    let folder = tempfile::tempdir().unwrap();
    crate::write(folder.path(), "readme.md", "sea cliffs");
    crate::write(folder.path(), "ocean-notes.txt", "waves");
    let store = tempfile::tempdir().unwrap();
    let (window, _) = crate::open_app_with_session(
        cx,
        viewer::Launch::Folders(vec![folder.path().to_owned()]),
        viewer::Session {
            search_dir: Some(store.path().to_owned()),
            ..Default::default()
        },
    );
    // Sidebar filter narrows only the tree.
    type_query(cx, window, "readme");
    assert_eq!(
        rows_now(cx, window),
        [
            folder.path().file_name().unwrap().to_str().unwrap(),
            "readme.md"
        ]
    );

    // Opening Stage Search (`⌘K` / Title Bar) leaves sidebar tree and filter intact.
    crate::click(cx, window, "title-search");
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find("tree").visible());
        assert!(w.find("stage-search").visible());
        assert!(w.find("search-scope").visible());
        assert!(w.find("search-kind").visible());
        assert!(w.find("search-model-banner").visible());
    })
    .unwrap();

    // Instant Phase 1 lexical search works without downloading the model and writes zero files to storage.
    crate::type_stage_search(cx, window, "ocean");
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find(("search-hit", 0usize)).visible());
        assert_eq!(
            w.find(("search-hit", 0usize)).label(),
            Some("ocean-notes.txt")
        );
    })
    .unwrap();
    crate::click(cx, window, "search-dismiss-banner");
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("search-model-banner").is_none());
    })
    .unwrap();
    assert!(store.path().read_dir().unwrap().next().is_none());
    // Sidebar filter query was never overwritten by Stage Search.
    assert_eq!(filter_value(cx, window), "readme");
}

#[gpui_kit::test]
fn search_opens_on_the_stage_with_its_scope_and_modality_controls(cx: &mut TestAppContext) {
    let root = crate::folder(&[("album/photo.txt", "waves")]);
    let store = tempfile::tempdir().unwrap();
    let (window, view) = crate::open_app_with_session(
        cx,
        viewer::Launch::Folders(vec![root.path().to_owned()]),
        viewer::Session {
            search_dir: Some(store.path().to_owned()),
            ..Default::default()
        },
    );
    let child = node(cx, &view, "album");
    crate::double_click(cx, window, row(child));
    assert_eq!(crate::current(cx, &view), Some(child));
    cx.run_until_parked();
    dispatch(cx, window, viewer::keys::OpenSearch);
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find("stage-search").visible());
        assert_eq!(w.find("search-scope").label(), Some("All Folders"));
        assert!(w.find("search-kind").visible());
        w.within("search-kind").click(ElementId::from(1usize), cx);
    })
    .unwrap();
    crate::click(cx, window, "index-settings");
    crate::click(cx, window, "search-done");
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find("stage-search").visible());
        assert!(w.find("search-kind").visible());
    })
    .unwrap();
}

#[gpui_kit::test]
fn indexes_can_be_managed_directly_while_browsing(cx: &mut TestAppContext) {
    let root = crate::folder(&[("album/photo.txt", "waves")]);
    let store = tempfile::tempdir().unwrap();
    let (window, _) = crate::open_app_with_session(
        cx,
        viewer::Launch::Folders(vec![root.path().to_owned()]),
        viewer::Session {
            search_dir: Some(store.path().to_owned()),
            ..Default::default()
        },
    );
    crate::click(cx, window, "index-settings");
    // The tree stays mounted behind the native Index Settings dialog.
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find("tree").visible());
        assert!(w.find("search-storage").visible());
    })
    .unwrap();
    crate::click(cx, window, "search-done");
    assert!(rows_now(cx, window).iter().any(|row| row == "album"));
    assert!(store.path().read_dir().unwrap().next().is_none());
}

#[gpui_kit::test]
fn index_settings_open_from_search_and_with_nothing_open(cx: &mut TestAppContext) {
    let root = crate::folder(&[("album/photo.txt", "waves")]);
    let store = tempfile::tempdir().unwrap();
    let session = || viewer::Session {
        search_dir: Some(store.path().to_owned()),
        ..Default::default()
    };
    let shown = |cx: &mut TestAppContext, window| {
        cx.update_window(window, |_, w, cx| {
            w.render_frame(cx);
            w.try_find("search-storage").is_some()
        })
        .unwrap()
    };
    let launch = viewer::Launch::Folders(vec![root.path().to_owned()]);
    let (window, _) = crate::open_app_with_session(cx, launch, session());
    crate::click(cx, window, "title-search");
    crate::click(cx, window, "search-mode");
    assert!(!shown(cx, window));
    crate::choose_popup_item(cx, window, "Index Settings…");
    assert!(shown(cx, window));

    let (window, _) = crate::open_app_with_session(cx, viewer::Launch::Empty, session());
    dispatch(cx, window, viewer::keys::OpenSearch);
    assert!(!shown(cx, window));
    crate::click(cx, window, "more");
    crate::choose_popup_item(cx, window, "Index Settings…");
    assert!(shown(cx, window));
}

#[gpui_kit::test]
fn a_standalone_file_searches_by_name_without_touching_storage(cx: &mut TestAppContext) {
    let dir = crate::folder(&[("single.md", "just this file")]);
    let store = tempfile::tempdir().unwrap();
    let (window, _) = crate::open_app_with_session(
        cx,
        viewer::Launch::Folders(vec![dir.path().join("single.md")]),
        viewer::Session {
            search_dir: Some(store.path().to_owned()),
            ..Default::default()
        },
    );
    dispatch(cx, window, viewer::keys::OpenSearch);
    crate::type_stage_search(cx, window, "single");
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find(("search-hit", 0usize)).visible());
        assert_eq!(w.find(("search-hit", 0usize)).label(), Some("single.md"));
    })
    .unwrap();
    assert!(store.path().read_dir().unwrap().next().is_none());
}

#[gpui_kit::test]
fn adding_folders_and_files_never_starts_a_model_download_and_the_setting_is_saved(
    cx: &mut TestAppContext,
) {
    let source = crate::folder(&[("plan.md", "notes")]);
    let storage = tempfile::tempdir().unwrap();
    let settings = tempfile::tempdir().unwrap();
    let store = viewer::StateStore::at(settings.path().join("state.json"));
    let (window, view) = crate::open_app_with_session(
        cx,
        viewer::Launch::Empty,
        viewer::Session {
            search_dir: Some(storage.path().to_owned()),
            store: Some(store.clone()),
            ..viewer::Session::default()
        },
    );
    let standalone = crate::folder(&[("single.md", "opened alone")]);
    view.update(cx, |v, cx| {
        v.open_paths(
            vec![
                source.path().to_owned(),
                standalone.path().join("single.md"),
            ],
            cx,
        );
    });
    cx.run_until_parked();
    assert!(storage.path().read_dir().unwrap().next().is_none());
    dispatch(cx, window, viewer::keys::ManageContentSearch);
    crate::click(cx, window, "automatic-indexing");
    cx.executor().advance_clock(viewer::SAVE_DELAY);
    cx.run_until_parked();
    assert!(store.load().unwrap().indexing_paused);
    assert!(storage.path().read_dir().unwrap().next().is_none());
    crate::click(cx, window, "automatic-indexing");
    cx.executor().advance_clock(viewer::SAVE_DELAY);
    cx.run_until_parked();
    assert!(!store.load().unwrap().indexing_paused);
    assert!(storage.path().read_dir().unwrap().next().is_none());
}

#[gpui_kit::test]
fn filter_header_has_no_mode_switcher_and_shows_active_match_count(cx: &mut TestAppContext) {
    let (handle, _) = open_app(cx, tree(PROJECT));
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("search-mode").is_none());
        assert!(
            window
                .within("sidebar-footer")
                .find("index-settings")
                .visible()
        );
        assert!(window.try_find("filter-count").is_none());
    })
    .unwrap();

    type_query(cx, handle, "src");
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.find("filter-count").label(), Some("3"));
    })
    .unwrap();
    // It counts the files that match, not the rows open.
    dispatch(cx, handle, viewer::keys::CollapseAll);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.find("filter-count").label(), Some("3"));
    })
    .unwrap();

    press(cx, handle, "escape");
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("filter-count").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn damaged_model_surfaces_repair_and_destructive_removals_confirm_in_alert_dialog(
    cx: &mut TestAppContext,
) {
    let root = crate::folder(&[("album/photo.txt", "waves")]);
    let storage = tempfile::tempdir().unwrap();
    let revision = storage.path().join("gguf-q8-6ea3e3a3");
    let partial = storage.path().join("gguf-q8-6ea3e3a3.partial");
    std::fs::create_dir(&revision).unwrap();
    std::fs::write(revision.join("embeddinggemma-2-Q8_0.gguf"), b"short").unwrap();
    std::fs::create_dir(&partial).unwrap();
    std::fs::write(
        partial.join("embeddinggemma-2-Q8_0.gguf.part"),
        b"0123456789",
    )
    .unwrap();

    let (window, _) = crate::open_app_with_session(
        cx,
        viewer::Launch::Folders(vec![root.path().to_owned()]),
        viewer::Session {
            search_dir: Some(storage.path().to_owned()),
            ..Default::default()
        },
    );

    crate::click(cx, window, "index-settings");
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find("tree").visible());
        assert!(w.find("search-storage").visible());
        assert!(w.find("repair-model").visible());
        assert!(w.find("remove-model").visible());
    })
    .unwrap();

    // Opening destructive removal shows a native AlertDialog; Cancel keeps the files.
    crate::click(cx, window, "remove-model");
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("ok").label(), Some("Remove"));
        assert_eq!(w.find("cancel").label(), Some("Cancel"));
    })
    .unwrap();
    crate::click(cx, window, "cancel");
    assert!(revision.exists());

    // Confirming removal deletes the damaged revision and refreshes the dialog in place.
    crate::click(cx, window, "remove-model");
    crate::click(cx, window, "ok");
    assert!(!revision.exists());
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("repair-model").is_none());
        assert!(w.find("search-start").visible());
        assert!(w.find("discard-part").visible());
    })
    .unwrap();

    // Discarding the partial download also confirms through AlertDialog.
    crate::click(cx, window, "discard-part");
    crate::click(cx, window, "ok");
    assert!(!partial.exists());

    crate::click(cx, window, "search-done");
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("search-storage").is_none());
        assert!(w.find("tree").visible());
    })
    .unwrap();
}

#[gpui_kit::test]
fn index_settings_switches_profiles_compute_vision_media_and_persists(cx: &mut TestAppContext) {
    let root = crate::folder(&[("album/photo.txt", "waves")]);
    let storage = tempfile::tempdir().unwrap();
    let state_dir = tempfile::tempdir().unwrap();
    let state_path = state_dir.path().join("state.json");
    let store = viewer::StateStore::at(state_path.clone());

    let (window, _) = crate::open_app_with_session(
        cx,
        viewer::Launch::Folders(vec![root.path().to_owned()]),
        viewer::Session {
            search_dir: Some(storage.path().to_owned()),
            store: Some(store),
            indexing_paused: true,
            ..Default::default()
        },
    );

    // Fresh installs open Index Settings on Balanced (Q8) with profile, compute,
    // image detail, and media controls visible.
    crate::click(cx, window, "index-settings");
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find("search-storage").visible());
        assert!(w.find("profile-compact-q4").visible());
        assert!(w.find("profile-balanced-q8").visible());
        assert!(w.find("profile-full-bf16").visible());
        assert!(w.find("compute-auto").visible());
        assert!(w.find("compute-cpu").visible());
        assert!(w.find("resources-low").visible());
        assert!(w.find("resources-balanced").visible());
        assert!(w.find("resources-max").visible());
        assert!(w.find("vision-fast").visible());
        assert!(w.find("vision-balanced").visible());
        assert!(w.find("vision-detailed").visible());
        assert!(w.find("media-indexing-toggle").visible());
        assert!(w.find("search-start").visible());
        // Media encoder row only appears once the core model is installed.
        assert!(w.try_find("download-media").is_none());
    })
    .unwrap();

    // Switching profile, compute mode, image detail, and media toggle persists to state.json.
    crate::click(cx, window, "profile-full-bf16");
    crate::click(cx, window, "compute-cpu");
    crate::click(cx, window, "resources-low");
    crate::click(cx, window, "vision-detailed");
    crate::click(cx, window, "media-indexing-toggle");
    cx.executor().advance_clock(viewer::SAVE_DELAY);
    cx.run_until_parked();
    let saved = viewer::StateStore::at(state_path).load().unwrap();
    assert_eq!(saved.model_profile, Some(viewer::ModelProfile::FullBf16));
    assert_eq!(saved.compute_mode, viewer::ComputeMode::Cpu);
    assert_eq!(saved.indexing_resources, viewer::IndexingResources::Low);
    assert_eq!(saved.vision_detail, viewer::VisionDetail::Detailed);
    assert_eq!(saved.media_indexing, viewer::MediaIndexing::Disabled);

    // Re-enable media indexing, populate a sparse Balanced (Q8) + shared Q8 media
    // projector pack, and switch back to Balanced (Q8).
    crate::click(cx, window, "media-indexing-toggle");
    let q8_dir = storage.path().join("gguf-q8-6ea3e3a3");
    let mmproj_dir = storage.path().join("gguf-mmproj-q8-6ea3e3a3");
    std::fs::create_dir_all(&q8_dir).unwrap();
    std::fs::create_dir_all(&mmproj_dir).unwrap();
    std::fs::File::create(q8_dir.join("embeddinggemma-2-Q8_0.gguf"))
        .unwrap()
        .set_len(309_855_456)
        .unwrap();
    std::fs::File::create(mmproj_dir.join("mmproj-embeddinggemma-2-Q8_0.gguf"))
        .unwrap()
        .set_len(554_821_056)
        .unwrap();

    crate::click(cx, window, "profile-balanced-q8");
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find("remove-model").visible());
        assert!(w.find("remove-media").visible());
    })
    .unwrap();

    // Removing the media encoder confirms via AlertDialog and keeps the core text model installed.
    crate::click(cx, window, "remove-media");
    crate::click(cx, window, "ok");
    assert!(!mmproj_dir.exists());
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find("remove-model").visible());
        assert!(w.find("download-media").visible());
    })
    .unwrap();
}

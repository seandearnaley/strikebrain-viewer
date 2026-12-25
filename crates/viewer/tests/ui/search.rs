//! Full-width Stage Search view (`⌘K` / Title Bar search pill): instant
//! Phase 1 lexical search, multi-root scope switching, modality tabs, Grid and
//! List toggle, keyboard navigation, Back history restoration, multi-select
//! checkboxes, and context menus.

use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{AppContext as _, ElementId, Role, TestAppContext};
use viewer::{AppState, Launch, Session, StageView};

use crate::{
    choose_popup_item, click, current, dispatch, folder, node, open_app_with_session, press, read,
    row, type_stage_search, until, write,
};

#[gpui_kit::test]
fn command_k_and_title_bar_pill_open_stage_search_and_esc_closes_when_empty(
    cx: &mut TestAppContext,
) {
    let dir = folder(&[("notes.md", "alpha"), ("diagram.png", "png")]);
    let store = tempfile::tempdir().unwrap();
    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_owned()]),
        Session {
            search_dir: Some(store.path().to_owned()),
            ..Default::default()
        },
    );
    let notes = node(cx, &view, "notes.md");
    click(cx, handle, row(notes));
    assert_eq!(read(cx, &view, AppState::stage_view), StageView::FolderFile);

    // ⌘K opens Stage Search and focuses the search input while leaving the sidebar intact.
    press(cx, handle, "secondary-k");
    assert_eq!(read(cx, &view, AppState::stage_view), StageView::Search);
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find("stage-search").visible());
        assert!(w.find("stage-search-input").visible());
        assert!(w.find("tree").visible());
        assert!(w.find("title-search").visible());
        assert_eq!(w.find("stage-title").label(), Some("Search"));
    })
    .unwrap();

    // Esc with an empty query returns to the previous Stage view.
    press(cx, handle, "escape");
    assert_eq!(read(cx, &view, AppState::stage_view), StageView::FolderFile);
    assert_eq!(current(cx, &view), Some(notes));

    // Clicking the Title Bar search pill reopens Stage Search cleanly.
    click(cx, handle, "title-search");
    assert_eq!(read(cx, &view, AppState::stage_view), StageView::Search);
}

#[gpui_kit::test]
fn stage_search_searches_across_multiple_roots_and_switches_scope(cx: &mut TestAppContext) {
    let alpha = tempfile::tempdir().unwrap();
    let beta = tempfile::tempdir().unwrap();
    let alpha_root = alpha.path().join("alpha");
    let beta_root = beta.path().join("beta");
    std::fs::create_dir(&alpha_root).unwrap();
    std::fs::create_dir(&beta_root).unwrap();
    write(&alpha_root, "report-alpha.md", "metrics");
    write(&beta_root, "report-beta.md", "metrics");

    let store = tempfile::tempdir().unwrap();
    let (handle, _) = open_app_with_session(
        cx,
        Launch::Folders(vec![alpha_root, beta_root]),
        Session {
            search_dir: Some(store.path().to_owned()),
            ..Default::default()
        },
    );

    press(cx, handle, "secondary-k");
    type_stage_search(cx, handle, "report");

    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("search-scope").label(), Some("All Folders"));
        assert_eq!(w.find("search-status").label(), Some("2 matches"));
        assert!(w.find(("search-hit", 0usize)).visible());
        assert!(w.find(("search-hit", 1usize)).visible());
    })
    .unwrap();

    // Narrow scope to `alpha`: only alpha's match remains.
    click(cx, handle, "search-scope");
    choose_popup_item(cx, handle, "alpha");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("search-scope").label(), Some("alpha"));
        assert_eq!(w.find("search-status").label(), Some("1 match"));
        assert_eq!(
            w.find(("search-hit", 0usize)).label(),
            Some("report-alpha.md")
        );
        assert!(w.try_find(("search-hit", 1usize)).is_none());
    })
    .unwrap();

    // Return to All Folders: both matches return.
    click(cx, handle, "search-scope");
    choose_popup_item(cx, handle, "All Folders");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("search-status").label(), Some("2 matches"));
    })
    .unwrap();
}

#[gpui_kit::test]
fn stage_search_modality_sort_and_grid_list_toggle(cx: &mut TestAppContext) {
    let dir = folder(&[
        ("sunset-notes.md", "golden hour"),
        ("sunset-zeta.txt", "dusk"),
    ]);
    image::RgbImage::from_pixel(32, 32, image::Rgb([220, 120, 40]))
        .save(dir.path().join("sunset-photo.png"))
        .unwrap();
    let store = tempfile::tempdir().unwrap();
    let (handle, _) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_owned()]),
        Session {
            search_dir: Some(store.path().to_owned()),
            ..Default::default()
        },
    );

    press(cx, handle, "secondary-k");
    type_stage_search(cx, handle, "sunset");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("search-status").label(), Some("3 matches"));
    })
    .unwrap();

    // Images modality filters to sunset-photo.png only.
    cx.update_window(handle, |_, w, cx| {
        w.within("search-kind").click(ElementId::from(1usize), cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("search-status").label(), Some("1 match"));
        assert_eq!(
            w.find(("search-hit", 0usize)).label(),
            Some("sunset-photo.png")
        );
    })
    .unwrap();

    // Text modality shows both text files, and sort Z–A reverses their order.
    cx.update_window(handle, |_, w, cx| {
        w.within("search-kind").click(ElementId::from(4usize), cx);
    })
    .unwrap();
    cx.run_until_parked();
    click(cx, handle, "search-sort");
    choose_popup_item(cx, handle, "Name Z–A");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("search-status").label(), Some("2 matches"));
        assert_eq!(
            w.find(("search-hit", 0usize)).label(),
            Some("sunset-zeta.txt")
        );
        assert_eq!(
            w.find(("search-hit", 1usize)).label(),
            Some("sunset-notes.md")
        );
    })
    .unwrap();

    // Toggle to List layout and back to Grid layout.
    click(cx, handle, "search-layout-list");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find(("search-hit", 0usize)).visible());
        assert_eq!(
            w.find(("search-hit", 0usize)).label(),
            Some("sunset-zeta.txt")
        );
    })
    .unwrap();
    click(cx, handle, "search-layout-grid");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find(("search-hit", 0usize)).visible());
    })
    .unwrap();
}

#[gpui_kit::test]
fn stage_search_keyboard_opens_hit_and_back_restores_active_search(cx: &mut TestAppContext) {
    let dir = folder(&[("alpha-spec.md", "spec"), ("bravo-spec.md", "spec")]);
    let store = tempfile::tempdir().unwrap();
    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_owned()]),
        Session {
            search_dir: Some(store.path().to_owned()),
            ..Default::default()
        },
    );

    press(cx, handle, "secondary-k");
    type_stage_search(cx, handle, "spec");

    // Down from search input moves focus into search results; Right moves to hit 1; Enter opens it.
    press(cx, handle, "down");
    press(cx, handle, "right");
    press(cx, handle, "enter");

    assert_eq!(read(cx, &view, AppState::stage_view), StageView::FolderFile);
    assert_eq!(
        read(cx, &view, |s| s
            .current()
            .and_then(|id| s.name(id))
            .map(str::to_owned))
        .as_deref(),
        Some("bravo-spec.md")
    );

    // Go Back returns directly to Stage Search with the previous query and results still active.
    dispatch(cx, handle, viewer::keys::GoBack);
    assert_eq!(read(cx, &view, AppState::stage_view), StageView::Search);
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("search-status").label(), Some("2 matches"));
        assert!(w.find(("search-hit", 1usize)).visible());
    })
    .unwrap();

    // The file's view, which held keyboard focus, is gone. The window's
    // commands still work, and Forward goes back to the file.
    dispatch(cx, handle, viewer::keys::GoForward);
    assert_eq!(read(cx, &view, AppState::stage_view), StageView::FolderFile);
}

#[gpui_kit::test]
fn results_are_a_grid_or_a_list_with_the_selected_one_named(cx: &mut TestAppContext) {
    let dir = folder(&[("alpha-spec.md", "spec"), ("bravo-spec.md", "spec")]);
    let store = tempfile::tempdir().unwrap();
    let (handle, _) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_owned()]),
        Session {
            search_dir: Some(store.path().to_owned()),
            ..Default::default()
        },
    );
    press(cx, handle, "secondary-k");
    type_stage_search(cx, handle, "spec");
    press(cx, handle, "down");
    press(cx, handle, "right");
    let shown = |cx: &mut TestAppContext| {
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            let results = w.find("search-results");
            assert_eq!(results.label(), Some("Search results"));
            assert_eq!(results.focused(), Some(true));
            let second = w.find(("search-hit", 1usize));
            assert_eq!(second.selected(), Some(true));
            (results.role().unwrap(), second.role().unwrap())
        })
        .unwrap()
    };
    assert_eq!(shown(cx), (Role::Grid, Role::GridCell));
    click(cx, handle, "search-layout-list");
    assert_eq!(shown(cx), (Role::List, Role::ListItem));
}

#[gpui_kit::test]
fn copy_path_and_present_act_on_what_search_shows(cx: &mut TestAppContext) {
    let dir = folder(&[
        ("alpha-spec.md", "spec"),
        ("bravo-spec.md", "spec"),
        ("shown-before.txt", "x"),
    ]);
    let store = tempfile::tempdir().unwrap();
    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_owned()]),
        Session {
            search_dir: Some(store.path().to_owned()),
            ..Default::default()
        },
    );
    let before = node(cx, &view, "shown-before.txt");
    click(cx, handle, row(before));

    press(cx, handle, "secondary-k");
    type_stage_search(cx, handle, "spec");
    press(cx, handle, "down");
    press(cx, handle, "right");
    dispatch(cx, handle, viewer::keys::CopyPath);
    let copied = cx.read_from_clipboard().and_then(|item| item.text());
    let bravo = explorer::canonical(dir.path())
        .unwrap()
        .join("bravo-spec.md");
    assert_eq!(copied, Some(bravo.to_string_lossy().into_owned()));

    // The file shown before is behind the search: it is not presented.
    dispatch(cx, handle, viewer::keys::StartPresenting);
    assert!(!read(cx, &view, AppState::is_presenting));
    assert_eq!(read(cx, &view, AppState::stage_view), StageView::Search);
}

#[gpui_kit::test]
fn stage_search_checkboxes_and_context_menu_work_without_leaving_search(cx: &mut TestAppContext) {
    let dir = folder(&[("chart-one.md", "a"), ("chart-two.md", "b")]);
    let store = tempfile::tempdir().unwrap();
    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_owned()]),
        Session {
            search_dir: Some(store.path().to_owned()),
            ..Default::default()
        },
    );

    press(cx, handle, "secondary-k");
    type_stage_search(cx, handle, "chart");

    // Checking hits in Stage Search selects them in the workspace without navigating away.
    click(cx, handle, ("search-check", 0usize));
    click(cx, handle, ("search-check", 1usize));
    assert_eq!(read(cx, &view, AppState::selected_count), 2);
    assert_eq!(read(cx, &view, AppState::stage_view), StageView::Search);

    // Right-clicking a search hit opens the shared context menu.
    cx.update_window(handle, |_, w, cx| {
        w.right_click(("search-hit", 0usize), cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find_by_label("Copy 2 Paths").visible());
    })
    .unwrap();
}

#[gpui_kit::test]
fn stage_search_matches_file_body_text_without_model_or_disk_writes(cx: &mut TestAppContext) {
    let dir = folder(&[
        (
            "journal.md",
            "Opening note\nBioluminescent plankton drifted across the cove\n",
        ),
        ("other.txt", "nothing related here"),
    ]);
    let store = tempfile::tempdir().unwrap();
    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_owned()]),
        Session {
            search_dir: Some(store.path().to_owned()),
            ..Default::default()
        },
    );

    press(cx, handle, "secondary-k");
    type_stage_search(cx, handle, "bioluminescent");

    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("search-status").label(), Some("1 match"));
        assert_eq!(w.find(("search-hit", 0usize)).label(), Some("journal.md"));
    })
    .unwrap();

    // Opening the body-text match jumps straight to the file, and storage remains untouched.
    click(cx, handle, ("search-hit", 0usize));
    assert_eq!(read(cx, &view, AppState::stage_view), StageView::FolderFile);
    assert_eq!(
        read(cx, &view, |s| s
            .current()
            .and_then(|id| s.name(id))
            .map(str::to_owned))
        .as_deref(),
        Some("journal.md")
    );
    assert!(store.path().read_dir().unwrap().next().is_none());
}

#[gpui_kit::test]
fn stage_search_invalidates_cached_results_when_hidden_workspace_changes(cx: &mut TestAppContext) {
    let dir = folder(&[("alpha.md", "unique_lantern_token in alpha")]);
    let store = tempfile::tempdir().unwrap();
    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_owned()]),
        Session {
            search_dir: Some(store.path().to_owned()),
            ..Default::default()
        },
    );

    press(cx, handle, "secondary-k");
    type_stage_search(cx, handle, "unique_lantern_token");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("search-status").label(), Some("1 match"));
    })
    .unwrap();

    // Leave Stage Search so it is hidden while the workspace changes.
    click(cx, handle, ("search-hit", 0usize));
    assert_eq!(read(cx, &view, AppState::stage_view), StageView::FolderFile);

    // Add a second matching file and refresh while Stage Search is hidden.
    write(dir.path(), "bravo.md", "unique_lantern_token in bravo");
    dispatch(cx, handle, viewer::keys::Refresh);

    // Reopening Stage Search via Back refreshes the cached results without retyping.
    dispatch(cx, handle, viewer::keys::GoBack);
    assert_eq!(read(cx, &view, AppState::stage_view), StageView::Search);
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("search-status").label(), Some("2 matches"));
    })
    .unwrap();
}

fn create_sparse_model_pack(store: &std::path::Path) -> std::path::PathBuf {
    let revision = store.join("gguf-q8-6ea3e3a3");
    std::fs::create_dir_all(&revision).expect("create test model revision directory");
    let file = std::fs::File::create(revision.join("embeddinggemma-2-Q8_0.gguf"))
        .expect("create sparse test model asset");
    file.set_len(309_855_456)
        .expect("size sparse test model asset");
    revision
}

#[gpui_kit::test]
async fn removing_model_stops_hidden_stage_search_worker_before_deleting(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let dir = folder(&[("notes.md", "cobalt sky over the harbor")]);
    let store = tempfile::tempdir().unwrap();
    let revision = create_sparse_model_pack(store.path());

    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_owned()]),
        Session {
            search_dir: Some(store.path().to_owned()),
            indexing_paused: true,
            ..Default::default()
        },
    );

    press(cx, handle, "secondary-k");
    type_stage_search(cx, handle, "cobalt");

    // Wait for the persistent hybrid-search worker thread to acquire `use.lock`
    // and publish its Phase 2 completion.
    let use_lock = store.path().join("use.lock");
    until(cx, "hybrid worker acquires use.lock", |cx| {
        let locked = use_lock.exists()
            && std::fs::OpenOptions::new()
                .write(true)
                .open(&use_lock)
                .is_ok_and(|f| f.try_lock().is_err());
        let has_hit = cx
            .update_window(handle, |_, w, cx| {
                w.render_frame(cx);
                w.try_find(("search-hit", 0usize)).is_some()
            })
            .unwrap();
        locked && has_hit
    })
    .await;

    // Leave Stage Search so the worker stays alive in the background while hidden.
    click(cx, handle, ("search-hit", 0usize));
    assert_eq!(read(cx, &view, AppState::stage_view), StageView::FolderFile);

    // Open Index Settings and remove the model; the app must stop the hidden worker
    // and wait for `use.lock` to release before deleting the model directory.
    click(cx, handle, "index-settings");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        w.within("index-settings-tabs")
            .click(ElementId::from(2usize), cx);
    })
    .unwrap();
    cx.run_until_parked();
    click(cx, handle, "remove-model");
    click(cx, handle, "ok");

    until(cx, "model directory is removed", |cx| {
        if revision.exists() {
            return false;
        }
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.try_find("search-start").is_some()
        })
        .unwrap()
    })
    .await;
    assert!(!revision.exists());
}

#[gpui_kit::test]
fn find_similar_entry_points_from_context_menu_and_image_hud_and_escape_cascade(
    cx: &mut TestAppContext,
) {
    let dir = folder(&[("notes.md", "studio setup notes")]);
    image::RgbImage::from_pixel(48, 48, image::Rgb([60, 140, 210]))
        .save(dir.path().join("cover.png"))
        .unwrap();
    let store = tempfile::tempdir().unwrap();
    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_owned()]),
        Session {
            search_dir: Some(store.path().to_owned()),
            ..Default::default()
        },
    );

    // 1. Right-click a sidebar file row -> "Find Similar" opens Stage Search with seed chip.
    let notes = node(cx, &view, "notes.md");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        w.right_click(row(notes), cx);
    })
    .unwrap();
    cx.run_until_parked();
    choose_popup_item(cx, handle, "Find Similar");
    assert_eq!(read(cx, &view, AppState::stage_view), StageView::Search);
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(
            w.find("search-seed-chip").label(),
            Some("Similar to: notes.md")
        );
    })
    .unwrap();

    // Typing refinement text, then pressing Esc clears text -> chip -> closes search.
    type_stage_search(cx, handle, "cover");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find(("search-hit", 0usize)).label(), Some("cover.png"));
    })
    .unwrap();
    press(cx, handle, "escape");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(
            w.try_find("search-seed-chip").is_some(),
            "first Esc clears refinement text while preserving seed chip"
        );
    })
    .unwrap();
    press(cx, handle, "escape");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(
            w.try_find("search-seed-chip").is_none(),
            "second Esc clears seed chip"
        );
    })
    .unwrap();
    press(cx, handle, "escape");
    assert_ne!(read(cx, &view, AppState::stage_view), StageView::Search);

    // 2. Stage Image HUD `stage-find-similar` button seeds Stage Search with the image.
    let cover = node(cx, &view, "cover.png");
    click(cx, handle, row(cover));
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find("image-hud").visible());
        assert!(w.find("stage-find-similar").visible());
    })
    .unwrap();
    click(cx, handle, "stage-find-similar");
    assert_eq!(read(cx, &view, AppState::stage_view), StageView::Search);
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(
            w.find("search-seed-chip").label(),
            Some("Similar to: cover.png")
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn stage_search_clear_done_recent_and_up_arrow_return_to_input(cx: &mut TestAppContext) {
    let dir = folder(&[("alpha-guide.md", "alpha"), ("beta-guide.md", "beta")]);
    let store = tempfile::tempdir().unwrap();
    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_owned()]),
        Session {
            search_dir: Some(store.path().to_owned()),
            ..Default::default()
        },
    );
    let alpha = node(cx, &view, "alpha-guide.md");
    click(cx, handle, row(alpha));
    assert_eq!(read(cx, &view, AppState::stage_view), StageView::FolderFile);

    press(cx, handle, "secondary-k");
    type_stage_search(cx, handle, "alpha");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("search-status").label(), Some("1 match"));
        assert!(w.find("search-clear").visible());
        assert!(w.find("search-close").visible());
    })
    .unwrap();

    // Down into results, then Up from row 0 returns focus smoothly to the search input.
    press(cx, handle, "down");
    press(cx, handle, "up");
    press(cx, handle, "escape");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find("search-idle").visible());
        assert!(w.find("search-recent").visible());
        assert_eq!(
            w.find(("search-recent-item", 0usize)).label(),
            Some("alpha")
        );
    })
    .unwrap();

    // Clicking a recent query pill immediately re-runs the search.
    click(cx, handle, ("search-recent-item", 0usize));
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("search-status").label(), Some("1 match"));
        assert_eq!(
            w.find(("search-hit", 0usize)).label(),
            Some("alpha-guide.md")
        );
    })
    .unwrap();

    // Explicit Clear button clears query & results, returning to idle with recents intact.
    click(cx, handle, "search-clear");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find("search-idle").visible());
        assert!(w.try_find("search-clear").is_none());
        assert!(w.find("search-recent").visible());
    })
    .unwrap();

    // Clearing recents hides the recent strip cleanly.
    click(cx, handle, "search-recent-clear");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("search-recent").is_none());
    })
    .unwrap();

    // Done button closes Stage Search and returns to the previous file view.
    click(cx, handle, "search-close");
    assert_eq!(read(cx, &view, AppState::stage_view), StageView::FolderFile);
    assert_eq!(current(cx, &view), Some(alpha));
}

#[gpui_kit::test]
fn stage_search_mode_and_filters_menus_chips_and_reset(cx: &mut TestAppContext) {
    let dir = folder(&[("asset-small.txt", "tiny payload")]);
    std::fs::File::create(dir.path().join("asset-large.bin"))
        .unwrap()
        .set_len(2 * 1024 * 1024)
        .unwrap();
    let store = tempfile::tempdir().unwrap();
    let (handle, _) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_owned()]),
        Session {
            search_dir: Some(store.path().to_owned()),
            ..Default::default()
        },
    );

    press(cx, handle, "secondary-k");
    type_stage_search(cx, handle, "asset");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("search-status").label(), Some("2 matches"));
        assert_eq!(w.find("search-filters").label(), Some("Filters"));
        assert!(w.try_find("search-reset-filters").is_none());
    })
    .unwrap();

    // Apply < 1 MB size filter: narrows to asset-small.txt and shows active filter chip + count.
    click(cx, handle, "search-filters");
    choose_popup_item(cx, handle, "< 1 MB");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("search-filters").label(), Some("Filters · 1"));
        assert!(w.find("search-chip-size").visible());
        assert!(w.find("search-reset-filters").visible());
        assert_eq!(w.find("search-status").label(), Some("1 match"));
        assert_eq!(
            w.find(("search-hit", 0usize)).label(),
            Some("asset-small.txt")
        );
    })
    .unwrap();

    // Switch to Exact mode: hides the model download banner and displays Mode chip.
    click(cx, handle, "search-mode");
    choose_popup_item(cx, handle, "Exact (Names & text only)");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find("search-chip-mode").visible());
        assert!(w.try_find("search-model-banner").is_none());
    })
    .unwrap();

    // Reset button restores default mode and filters in one click.
    click(cx, handle, "search-reset-filters");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("search-filters").label(), Some("Filters"));
        assert!(w.try_find("search-chip-size").is_none());
        assert!(w.try_find("search-chip-mode").is_none());
        assert!(w.try_find("search-reset-filters").is_none());
        assert_eq!(w.find("search-status").label(), Some("2 matches"));
    })
    .unwrap();
}

#[gpui_kit::test]
fn stage_search_hover_similar_button_pivots_and_clear_resets_seed(cx: &mut TestAppContext) {
    let dir = folder(&[("studio-notes.md", "drum rack"), ("studio-mix.txt", "bus")]);
    let store = tempfile::tempdir().unwrap();
    let (handle, _) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_owned()]),
        Session {
            search_dir: Some(store.path().to_owned()),
            ..Default::default()
        },
    );

    press(cx, handle, "secondary-k");
    type_stage_search(cx, handle, "studio");

    // Hovering a hit reveals its 1-click Find Similar action.
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        w.hover(("search-hit", 0usize), cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        let similar = w.find(("search-similar", 0usize));
        assert!(similar.visible());
        assert_eq!(similar.label(), Some("Find Similar"));
        w.click(("search-similar", 0usize), cx);
    })
    .unwrap();
    cx.run_until_parked();

    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(
            w.find("search-seed-chip")
                .label()
                .is_some_and(|l| l.starts_with("Similar to: studio-"))
        );
        assert!(w.find("search-clear").visible());
    })
    .unwrap();

    // Explicit Clear button clears the seed chip too in one click.
    click(cx, handle, "search-clear");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("search-seed-chip").is_none());
        assert!(w.find("search-idle").visible());
    })
    .unwrap();
}

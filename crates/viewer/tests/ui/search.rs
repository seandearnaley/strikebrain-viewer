//! Full-width Stage Search view (`⌘K` / Title Bar search pill): instant
//! Phase 1 lexical search, multi-root scope switching, modality tabs, Grid and
//! List toggle, keyboard navigation, Back history restoration, multi-select
//! checkboxes, and context menus.

use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{AppContext as _, ElementId, TestAppContext};
use viewer::{AppState, Launch, Session, StageView};

use crate::{
    choose_popup_item, click, current, dispatch, folder, node, open_app_with_session, press, read,
    row, type_stage_search,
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
    crate::write(&alpha_root, "report-alpha.md", "metrics");
    crate::write(&beta_root, "report-beta.md", "metrics");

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
        w.within("search-kind").click(ElementId::from(2usize), cx);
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

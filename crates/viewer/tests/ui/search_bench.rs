//! Opt-in benchmark against a real mounted folder. Uses the normal window,
//! search worker, preview keys and rendering path on GPUI's test platform.
use std::path::PathBuf;
use std::time::{Duration, Instant};

use super::search_support::{samples, status};
use super::{click, current, dispatch, open_app_with_session, press, read, type_query};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, TestAppContext};
use viewer::{Launch, Session};

#[gpui_kit::test]
#[ignore = "real NAS, opt-in model download and UI timing"]
fn browsing_during_content_index(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let folder = PathBuf::from(std::env::var_os("EXPLORER_SCAN_ROOT").unwrap());
    let store = PathBuf::from(std::env::var_os("STRIKEBRAIN_VIEWER_SEARCH_DIR").unwrap());
    let (window, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![folder.clone()]),
        Session {
            indexing_paused: true,
            search_dir: Some(store.clone()),
            ..Session::default()
        },
    );
    let before = samples(cx, window, &view);
    crate::search_scope(cx, window, "Contents");
    type_query(cx, window, "metallic skull sculpture");
    press(cx, window, "enter");
    let started = Instant::now();
    while status(cx, window, "search-status").is_none() {
        assert!(
            started.elapsed() < Duration::from_secs(120),
            "search did not yield a result"
        );
        std::thread::yield_now();
    }
    let first = started.elapsed();
    crate::search_scope(cx, window, "File Names");
    let start_active = status(cx, window, "search-activity").expect("indexing must be active");
    let active = samples(cx, window, &view);
    let end_active = status(cx, window, "search-activity").expect("indexing must still be active");
    crate::search_scope(cx, window, "Contents");
    let final_status = loop {
        if let Some(s) = status(cx, window, "search-status")
            && s.ends_with(" indexed")
        {
            break s;
        }
        assert!(
            started.elapsed() < Duration::from_secs(240),
            "indexing incomplete"
        );
        std::thread::park_timeout(Duration::from_millis(20));
    };
    let elapsed = started.elapsed();
    assert!(
        cx.update_window(window, |_, w, _| w
            .try_find(("search-hit", 0usize))
            .is_some())
            .unwrap()
    );
    click(cx, window, ("search-hit", 0usize));
    assert!(current(cx, &view).is_some());
    crate::search_scope(cx, window, "File Names");
    let after = samples(cx, window, &view);
    cx.update_window(window, |_, w, _| w.remove_window())
        .unwrap();
    drop(view);
    cx.run_until_parked();
    let (reopened, _) = open_app_with_session(
        cx,
        Launch::Folders(vec![folder]),
        Session {
            indexing_paused: true,
            search_dir: Some(store),
            ..Session::default()
        },
    );
    crate::search_scope(cx, reopened, "Contents");
    type_query(cx, reopened, "metallic skull sculpture");
    let restarted = Instant::now();
    press(cx, reopened, "enter");
    while status(cx, reopened, "search-status").as_deref() != Some(&final_status) {
        assert_eq!(status(cx, reopened, "search-interrupted"), None);
        assert!(
            restarted.elapsed() < Duration::from_secs(120),
            "cached search did not finish"
        );
        std::thread::yield_now();
    }
    let reopen_seconds = restarted.elapsed().as_secs_f64();
    let report = serde_json::json!({"idle_before_us":before,"indexing_us":active,"idle_after_us":after,"start_active":start_active,"end_active":end_active,"result":final_status,"first_seconds":first.as_secs_f64(),"total_seconds":elapsed.as_secs_f64(),"reopen_seconds":reopen_seconds});
    std::fs::write(
        std::env::var_os("STRIKEBRAIN_BENCH_RESULT").unwrap(),
        serde_json::to_vec_pretty(&report).unwrap(),
    )
    .unwrap();
}

fn choose_kind(cx: &mut TestAppContext, window: AnyWindowHandle, index: usize) {
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        w.within("content-kind")
            .click(gpui_kit::ElementId::from(index), cx);
    })
    .expect("choose a content kind");
    cx.run_until_parked();
}

fn indexed(cx: &mut TestAppContext, window: AnyWindowHandle, expected: &str) {
    let start = Instant::now();
    while status(cx, window, "search-status").as_deref() != Some(expected) {
        assert_eq!(status(cx, window, "search-interrupted"), None);
        assert!(
            start.elapsed() < Duration::from_secs(180),
            "index did not reach {expected}"
        );
        std::thread::park_timeout(Duration::from_millis(20));
    }
}

fn mixed_source() -> tempfile::TempDir {
    let folder = crate::folder(&[
        (
            "one.txt",
            "A violinist performs a concerto on stage with the symphony orchestra.",
        ),
        (
            "two.txt",
            "Waves crash on a rocky coast near a lighthouse. A salty breeze blows across the beach.",
        ),
    ]);
    for (name, rgb) in [("three.png", [0, 0, 255]), ("four.png", [255, 0, 0])] {
        image::RgbImage::from_pixel(128, 128, image::Rgb(rgb))
            .save(folder.path().join(name))
            .expect("write the fixture");
    }
    std::fs::write(folder.path().join("damaged.png"), b"invalid image").expect("write the fixture");
    folder
}

#[gpui_kit::test]
#[ignore = "downloads real Google weights and runs local semantic inference"]
fn fresh_download_finds_semantic_matches_and_previews_them(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let folder = mixed_source();
    // A user can add an ancestor of the app’s own search storage.
    let storage = tempfile::tempdir_in(folder.path()).unwrap();
    let (window, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![folder.path().to_owned()]),
        Session {
            indexing_paused: true,
            search_dir: Some(storage.path().to_owned()),
            ..Session::default()
        },
    );
    crate::search_scope(cx, window, "Contents");
    choose_kind(cx, window, 2);
    type_query(cx, window, "where can I hear the ocean surf?");
    press(cx, window, "enter");
    assert!(storage.path().read_dir().unwrap().next().is_none());
    click(cx, window, "search-start");
    indexed(cx, window, "2 indexed");
    assert!(status(cx, window, "skipped-files").is_none());
    dispatch(cx, window, viewer::keys::FocusFilter);
    press(cx, window, "down");
    assert_eq!(
        read(cx, &view, |s| s
            .current()
            .and_then(|id| s.name(id))
            .map(str::to_owned))
        .as_deref(),
        Some("two.txt")
    );
    click(cx, window, "result-sort");
    crate::choose_popup_item(cx, window, "Name A–Z");
    click(cx, window, ("search-hit", 0usize));
    assert_eq!(
        read(cx, &view, |s| s
            .current()
            .and_then(|id| s.name(id))
            .map(str::to_owned))
        .as_deref(),
        Some("one.txt")
    );
    let first = current(cx, &view);
    press(cx, window, "down");
    assert_ne!(current(cx, &view), first);
    choose_kind(cx, window, 1);
    indexed(cx, window, "2 indexed");
    // A different kind can finish with the same indexed count. Wait for its issue summary.
    let start = Instant::now();
    while status(cx, window, "skipped-files").is_none() {
        assert!(start.elapsed() < Duration::from_secs(30));
    }
    click(cx, window, "skipped-files");
    click(cx, window, "dismiss-skips");
    assert!(status(cx, window, "skipped-files").is_none());
    assert!(status(cx, window, "show-skips").is_some());
    choose_kind(cx, window, 0);
    indexed(cx, window, "4 indexed");
    assert!(status(cx, window, "skipped-files").is_none());
    click(cx, window, "show-skips");
    assert!(status(cx, window, "skipped-files").is_some());
    click(cx, window, "result-sort");
    crate::choose_popup_item(cx, window, "Relevance");
    cx.update_window(window, |_, w, cx| {
        w.click("filter", cx);
        w.press("secondary-a", cx);
        w.input("a solid blue square", cx);
    })
    .unwrap();
    let start = Instant::now();
    loop {
        cx.run_until_parked();
        if cx
            .update_window(window, |_, w, cx| {
                w.render_frame(cx);
                w.try_find(("search-hit", 0usize)).is_some()
            })
            .unwrap()
        {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "query did not finish"
        );
    }
    click(cx, window, ("search-hit", 0usize));
    assert_eq!(
        read(cx, &view, |s| s
            .current()
            .and_then(|id| s.name(id))
            .map(str::to_owned))
        .as_deref(),
        Some("three.png")
    );
}

#[gpui_kit::test]
#[ignore = "uses the real model and exercises automatic indexing through the window"]
fn automatic_indexing_follows_folder_lifecycle_after_consent(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let folder = mixed_source();
    let storage = tempfile::tempdir().unwrap();
    let (window, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![folder.path().to_owned()]),
        Session {
            search_dir: Some(storage.path().to_owned()),
            ..Session::default()
        },
    );
    crate::search_scope(cx, window, "Contents");
    type_query(cx, window, "waves crashing onto the shore");
    press(cx, window, "enter");
    assert!(storage.path().read_dir().unwrap().next().is_none());
    // A completed download waiting for verification also exercises first-use consent.
    // Copy into the isolated store so the app never writes to the supplied fixture.
    if let Some(fixture) = std::env::var_os("STRIKEBRAIN_TEST_MODEL_REVISION") {
        let fixture = PathBuf::from(fixture);
        let mut name = fixture
            .file_name()
            .expect("model revision directory")
            .to_owned();
        name.push(".partial");
        let staged = storage.path().join(name);
        std::fs::create_dir(&staged).unwrap();
        for file in std::fs::read_dir(fixture).unwrap() {
            let file = file.unwrap();
            std::fs::copy(file.path(), staged.join(file.file_name())).unwrap();
        }
    }
    click(cx, window, "search-start");
    indexed(cx, window, "4 indexed");
    assert!(
        status(cx, window, "library-activity")
            .unwrap()
            .starts_with("1 skipped in ")
    );
    click(cx, window, "dismiss-library-notice");
    assert!(status(cx, window, "library-activity").is_none());
    choose_kind(cx, window, 1);
    indexed(cx, window, "2 indexed");
    change_result_layout(cx, window);
    choose_kind(cx, window, 2);
    indexed(cx, window, "2 indexed");
    click(cx, window, ("search-hit", 0usize));
    assert_eq!(
        read(cx, &view, |s| s
            .current()
            .and_then(|id| s.name(id))
            .map(str::to_owned))
        .as_deref(),
        Some("two.txt")
    );

    // An explicit refresh updates the open query and removes deleted matches.
    std::fs::remove_file(folder.path().join("two.txt")).unwrap();
    dispatch(cx, window, viewer::keys::Refresh);
    indexed(cx, window, "1 indexed");
    click(cx, window, ("search-hit", 0usize));
    assert_eq!(
        read(cx, &view, |s| s
            .current()
            .and_then(|id| s.name(id))
            .map(str::to_owned))
        .as_deref(),
        Some("one.txt")
    );
    // Disconnecting a mounted source keeps its cached matches available to search.
    let elsewhere = tempfile::tempdir().unwrap();
    let offline = elsewhere.path().join("offline");
    std::fs::rename(folder.path(), &offline).unwrap();
    dispatch(cx, window, viewer::keys::Refresh);
    assert!(
        status(cx, window, "search-status")
            .unwrap()
            .ends_with("unavailable · 1 cached file")
    );
    let before = current(cx, &view);
    click(cx, window, ("search-hit", 0usize));
    assert_eq!(current(cx, &view), before);
    std::fs::rename(offline, folder.path()).unwrap();
    dispatch(cx, window, viewer::keys::Refresh);
    indexed(cx, window, "1 indexed");
    click(cx, window, ("search-hit", 0usize));
    assert_eq!(current(cx, &view), Some(crate::node(cx, &view, "one.txt")));
    let top = crate::node_at(cx, &view, folder.path());
    crate::state(cx, &view).update(cx, |state, cx| state.remove_folder(top, cx));
    cx.run_until_parked();
    assert!(status(cx, window, "search-status").is_none());
    assert!(status(cx, window, "library-activity").is_none());
}

#[gpui_kit::test]
#[ignore = "requires installed model weights for an isolated on-demand search"]
fn installed_model_searches_images_without_per_folder_consent(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let fixture = PathBuf::from(std::env::var_os("STRIKEBRAIN_TEST_MODEL_REVISION").unwrap());
    let storage = tempfile::tempdir().unwrap();
    let revision = storage.path().join(fixture.file_name().unwrap());
    std::fs::create_dir(&revision).unwrap();
    for file in std::fs::read_dir(&fixture).unwrap() {
        let file = file.unwrap();
        std::fs::copy(file.path(), revision.join(file.file_name())).unwrap();
    }
    let source = mixed_source();
    let (window, _) = open_app_with_session(
        cx,
        Launch::Folders(vec![source.path().to_owned()]),
        Session {
            indexing_paused: true,
            search_dir: Some(storage.path().to_owned()),
            ..Session::default()
        },
    );
    crate::search_scope(cx, window, "Contents");
    choose_kind(cx, window, 1);
    type_query(cx, window, "blue square");
    press(cx, window, "enter");
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert!(
            w.try_find("search-consent").is_none(),
            "asked to index again after model installation"
        );
    })
    .unwrap();
    indexed(cx, window, "2 indexed");
    click(cx, window, ("search-hit", 0usize));
}

fn change_result_layout(cx: &mut TestAppContext, window: AnyWindowHandle) {
    click(cx, window, "results-list");
    click(cx, window, "result-sort");
    crate::choose_popup_item(cx, window, "Name A–Z");
    click(cx, window, "match-limit");
    crate::choose_popup_item(cx, window, "Top 50");
    click(cx, window, "results-gallery");
    click(cx, window, "index-settings");
    assert!(
        cx.update_window(window, |_, w, _| w.find("search-diagnostics").visible())
            .expect("open index settings")
    );
    click(cx, window, "search-done");
    indexed(cx, window, "2 indexed");
    click(cx, window, "result-sort");
    crate::choose_popup_item(cx, window, "Relevance");
}

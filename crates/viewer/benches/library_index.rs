//! Run on the OS main thread so GPUI can construct the native low-priority executor.
#[path = "../tests/support/search.rs"]
mod search_support;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui_kit::{AppContext as _, TestAppContext};
use search_support::{
    click, current, dispatch, open_app_with_session, press, samples, search_scope, status,
    type_query,
};
use viewer::{Launch, Session};

fn main() {
    measure(&mut TestAppContext::single());
}

fn measure(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let folder = PathBuf::from(
        std::env::var_os("EXPLORER_SCAN_ROOT").expect("set EXPLORER_SCAN_ROOT to an image folder"),
    );
    let store =
        PathBuf::from(std::env::var_os("STRIKEBRAIN_VIEWER_SEARCH_DIR").expect(
            "set STRIKEBRAIN_VIEWER_SEARCH_DIR to an isolated store with the model installed",
        ));
    let started = Instant::now();
    let (window, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![folder.clone()]),
        Session {
            index_executor: Some(gpui_kit::platform::background_executor),
            search_dir: Some(store.clone()),
            ..Session::default()
        },
    );
    let (activity, expected) = loop {
        if let Some(label) = status(cx, window, "library-activity")
            && let Some((_, total)) = label.rsplit_once(" of ")
            && !label.contains("· 0 of")
        {
            let expected = format!("{total} indexed");
            break (label, expected);
        }
        assert!(started.elapsed() < Duration::from_secs(30));
    };
    let active = samples(cx, window, &view);
    let during = status(cx, window, "library-activity").expect("indexing overlaps the previews");
    search_scope(cx, window, "Contents");
    type_query(cx, window, "metallic skull sculpture");
    let submitted = Instant::now();
    press(cx, window, "enter");
    while status(cx, window, "search-status").is_none_or(|s| s == "0 indexed") {
        assert!(submitted.elapsed() < Duration::from_secs(30));
    }
    let first = submitted.elapsed();
    assert!(status(cx, window, "library-activity").is_some());
    while status(cx, window, "library-activity").is_some()
        || status(cx, window, "search-status").as_deref() != Some(expected.as_str())
    {
        assert!(started.elapsed() < Duration::from_secs(120));
        std::thread::park_timeout(Duration::from_millis(20));
    }
    let cold = started.elapsed();
    let final_status =
        status(cx, window, "search-status").expect("completed search shows its count");
    assert_eq!(final_status, expected);
    click(cx, window, ("search-hit", 0usize));
    assert!(current(cx, &view).is_some());
    search_scope(cx, window, "File Names");
    let idle = samples(cx, window, &view);
    cx.update_window(window, |_, w, _| w.remove_window())
        .expect("close the first window");
    drop(view);
    cx.run_until_parked();
    let reopened = Instant::now();
    let (window, _) = open_app_with_session(
        cx,
        Launch::Folders(vec![folder]),
        Session {
            index_executor: Some(gpui_kit::platform::background_executor),
            search_dir: Some(store),
            ..Session::default()
        },
    );
    dispatch(cx, window, viewer::keys::ManageContentSearch);
    loop {
        if status(cx, window, "library-source-0").is_some_and(|s| s.ends_with(&expected)) {
            break;
        }
        assert!(reopened.elapsed() < Duration::from_secs(30));
    }
    let warm = reopened.elapsed();
    click(cx, window, "search-done");
    search_scope(cx, window, "Contents");
    type_query(cx, window, "metallic skull sculpture");
    let submitted = Instant::now();
    press(cx, window, "enter");
    while status(cx, window, "search-status").as_deref() != Some(expected.as_str()) {
        assert!(submitted.elapsed() < Duration::from_secs(30));
    }
    let report = serde_json::json!({
        "active": activity,
        "during": during,
        "indexed": final_status,
        "preview_p95_us": active[113],
        "idle_p95_us": idle[113],
        "first_query_ms": first.as_millis(),
        "cold_ms": cold.as_millis(),
        "warm_ms": warm.as_millis(),
        "warm_query_ms": submitted.elapsed().as_millis(),
    });
    std::fs::write(
        std::env::var_os("STRIKEBRAIN_BENCH_RESULT")
            .expect("set STRIKEBRAIN_BENCH_RESULT to the output path"),
        serde_json::to_vec_pretty(&report).expect("serialize benchmark timings"),
    )
    .expect("write benchmark timings");
}

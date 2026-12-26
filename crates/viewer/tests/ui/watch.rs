//! Live refresh against real folders and real file-system events. These
//! tests let the scheduler park, so the watcher's thread can wake the app,
//! and wait in real time with generous limits: events take some
//! milliseconds to arrive, then the app gathers them for 150 ms, or for up
//! to 2 s while rescans follow each other.

use std::path::Path;
use std::time::{Duration, Instant};

use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};
use viewer::keys::SelectAllFiles;
use viewer::{AppState, AppView, Launch, ScanStatus, Session};

use crate::races::click_when_the_tree_swaps;
use crate::stage::code_view;
use crate::{click, folder, node, not_found, open_app_with_session, read, row, until, write};

/// Opens the app over `dir`, following it on disk, in a 1000 x 700 window.
fn open_watching(cx: &mut TestAppContext, dir: &Path) -> (AnyWindowHandle, Entity<AppView>) {
    open_watching_all(cx, &[dir])
}

/// Opens the app over `dirs`, following each on disk.
fn open_watching_all(
    cx: &mut TestAppContext,
    dirs: &[&Path],
) -> (AnyWindowHandle, Entity<AppView>) {
    cx.executor().allow_parking();
    let launch = Launch::Folders(dirs.iter().map(|dir| dir.to_path_buf()).collect());
    let session = Session {
        watch: true,
        ..Session::default()
    };
    open_app_with_session(cx, launch, session)
}

/// Lets `duration` of real time pass, with the app running.
async fn pause(cx: &mut TestAppContext, duration: Duration) {
    let end = Instant::now() + duration;
    while Instant::now() < end {
        cx.background_executor
            .timer(Duration::from_millis(20))
            .await;
        cx.run_until_parked();
    }
}

/// The tree's paths, every node below each folder, inside its folder.
fn paths(cx: &mut TestAppContext, view: &Entity<AppView>) -> Vec<String> {
    read(cx, view, |state| {
        let tree = state.explorer().expect("a tree is on screen").tree();
        tree.ids()
            .filter_map(|id| {
                let folder = tree.folder_of(id).filter(|&folder| folder != id)?;
                Some(tree.path_from(folder, id))
            })
            .collect()
    })
}

fn has(cx: &mut TestAppContext, view: &Entity<AppView>, path: &str) -> bool {
    paths(cx, view).iter().any(|each| each == path)
}

fn current(cx: &mut TestAppContext, view: &Entity<AppView>) -> Option<String> {
    read(cx, view, |state| {
        let tree = state.explorer()?.tree();
        let current = tree.node(state.current()?)?;
        Some(tree.path_from(tree.folder_of(current)?, current))
    })
}

/// The text the code view holds.
fn code(cx: &mut TestAppContext, handle: AnyWindowHandle) -> Option<String> {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window
            .try_find("stage-code")
            .map(|_| code_view(window).value().unwrap_or_default().to_owned())
    })
    .expect("read the stage")
}

/// Waits until no scan runs and a quiet spell shows nothing more coming.
async fn settled(cx: &mut TestAppContext, view: &Entity<AppView>) -> u64 {
    until(cx, "the scans settle", |cx| {
        read(cx, view, |state| state.status() == ScanStatus::Idle)
    })
    .await;
    loop {
        let scans = read(cx, view, AppState::scans);
        pause(cx, Duration::from_millis(400)).await;
        if read(cx, view, AppState::scans) == scans {
            return scans;
        }
    }
}

/// Settles with nothing older still to come: events arrive in order, even the
/// late ones of the fixture's own writes, so a marker's comes after them.
async fn caught_up(cx: &mut TestAppContext, view: &Entity<AppView>, dirs: &[&Path]) -> u64 {
    const MARKER: &str = "marker.txt";
    settled(cx, view).await;
    for dir in dirs {
        write(dir, MARKER, "");
    }
    until(cx, "a marker shows in every folder", |cx| {
        let shown = paths(cx, view);
        shown.iter().filter(|path| *path == MARKER).count() == dirs.len()
    })
    .await;
    settled(cx, view).await
}

#[gpui_kit::test]
async fn files_created_deleted_renamed_and_changed_on_disk_show(cx: &mut TestAppContext) {
    let dir = folder(&[
        ("a.txt", "first a"),
        ("b.txt", "first b"),
        ("c.txt", "first c"),
        ("sub/inner.txt", "inner"),
    ]);
    let (handle, view) = open_watching(cx, dir.path());
    settled(cx, &view).await;
    // Every file checked, b.txt on the stage.
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.dispatch_action(Box::new(SelectAllFiles), cx);
    })
    .unwrap();
    let b = node(cx, &view, "b.txt");
    cx.update_window(handle, |_, window, cx| window.click(row(b), cx))
        .unwrap();
    until(cx, "b.txt is on the stage", |cx| {
        code(cx, handle).as_deref() == Some("first b")
    })
    .await;

    write(dir.path(), "new.txt", "new");
    until(cx, "a new file shows", |cx| has(cx, &view, "new.txt")).await;

    std::fs::remove_file(dir.path().join("a.txt")).unwrap();
    until(cx, "a deleted file goes", |cx| !has(cx, &view, "a.txt")).await;

    std::fs::rename(
        dir.path().join("sub/inner.txt"),
        dir.path().join("sub/moved.txt"),
    )
    .unwrap();
    until(cx, "a renamed file shows under its new name", |cx| {
        has(cx, &view, "sub/moved.txt") && !has(cx, &view, "sub/inner.txt")
    })
    .await;

    // The file on the stage changes: the stage reads it again.
    write(dir.path(), "b.txt", "second b, longer");
    until(cx, "the stage shows the new text", |cx| {
        code(cx, handle).as_deref() == Some("second b, longer")
    })
    .await;

    // The file on the stage goes: the stage moves to its neighbour.
    std::fs::remove_file(dir.path().join("b.txt")).unwrap();
    until(cx, "the stage moves to the next checked file", |cx| {
        current(cx, &view).as_deref() == Some("c.txt")
    })
    .await;
    until(cx, "the stage shows it", |cx| {
        code(cx, handle).as_deref() == Some("first c")
    })
    .await;
    // Checks carried across every rescan by path; with every file checked,
    // the files that appeared are checked too.
    assert_eq!(
        crate::checked(cx, &view),
        ["sub/moved.txt", "c.txt", "new.txt"]
    );
}

#[gpui_kit::test]
async fn a_change_rescans_only_the_folder_it_is_in(cx: &mut TestAppContext) {
    let (one, two) = (folder(&[("a.txt", "a")]), folder(&[("b.txt", "b")]));
    let (_, view) = open_watching_all(cx, &[one.path(), two.path()]);
    let scans = caught_up(cx, &view, &[one.path(), two.path()]).await;
    assert!(scans >= 2, "one scan per folder");

    write(two.path(), "new.txt", "n");
    until(cx, "the new file shows", |cx| has(cx, &view, "new.txt")).await;
    assert_eq!(settled(cx, &view).await, scans + 1, "one folder rescanned");
}

#[gpui_kit::test]
async fn a_file_opened_on_its_own_is_not_followed_and_refresh_reads_it_again(
    cx: &mut TestAppContext,
) {
    let dir = folder(&[("a.txt", "a"), ("b.txt", "b")]);
    let file = dir.path().join("b.txt");
    let (handle, view) = open_watching(cx, &file);
    let scans = settled(cx, &view).await;
    // Not followed, and not for want of a watcher: Refresh is no warning.
    assert_eq!(read(cx, &view, |state| state.watch_error().cloned()), None);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("refresh").is_none());
    })
    .unwrap();

    // The file changes: nothing reads it.
    write(dir.path(), "b.txt", "b, longer");
    pause(cx, Duration::from_millis(600)).await;
    assert_eq!(read(cx, &view, AppState::scans), scans, "no rescan");

    // Refresh reads it again: its new size, then, once it is gone, an
    // unreadable row with the system's message.
    let size = |cx: &mut TestAppContext| {
        read(cx, &view, |state| {
            let tree = state.explorer()?.tree();
            tree.size(tree.folders().next()?)
        })
    };
    let state = crate::state(cx, &view);
    state.update(cx, AppState::refresh);
    until(cx, "the new size shows", |cx| size(cx) == Some(9)).await;
    std::fs::remove_file(&file).unwrap();
    state.update(cx, AppState::refresh);
    let tooltip = |cx: &mut TestAppContext| {
        read(cx, &view, |state| {
            let tree = state.explorer()?.tree();
            state.folder_tooltip(tree.hold(tree.folders().next()?))
        })
    };
    until(cx, "the row is unreadable", |cx| {
        tooltip(cx).is_some_and(|text| text.contains('\n'))
    })
    .await;
    let tooltip = tooltip(cx).unwrap();
    assert_eq!(tooltip.lines().nth(1), Some(not_found().as_str()));
}

#[gpui_kit::test]
async fn a_busy_folder_the_ignore_rules_hide_never_rescans(cx: &mut TestAppContext) {
    let dir = folder(&[
        (".gitignore", "target/\n*.log\n"),
        ("src/main.rs", "fn main() {}"),
        ("target/.keep", ""),
    ]);
    let (_, view) = open_watching(cx, dir.path());
    let scans = caught_up(cx, &view, &[dir.path()]).await;

    // A build: 400 files written and rewritten under target/ over about a
    // second, and a log at the top.
    for round in 0..20 {
        for file in 0..10 {
            let path = format!("target/debug/deps/unit{file}.o");
            write(dir.path(), &path, format!("round {round}"));
            write(
                dir.path(),
                &format!("target/debug/build/{round}-{file}.d"),
                "d",
            );
        }
        write(dir.path(), "build.log", format!("round {round}"));
        pause(cx, Duration::from_millis(40)).await;
    }
    pause(cx, Duration::from_millis(600)).await;
    assert_eq!(read(cx, &view, AppState::scans), scans, "no rescan");
    assert!(!has(cx, &view, "target"));

    // The watcher is alive: a change it shows rescans, once.
    write(dir.path(), "src/lib.rs", "");
    until(cx, "the new file shows", |cx| has(cx, &view, "src/lib.rs")).await;
    let after = settled(cx, &view).await;
    assert_eq!(after, scans + 1, "one rescan for one change");
}

#[gpui_kit::test]
async fn rapid_changes_while_clicking_rows_never_panic(cx: &mut TestAppContext) {
    let dir = folder(&[
        ("a.txt", "a"),
        ("b.txt", "b"),
        ("c.txt", "c"),
        ("d.txt", "d"),
    ]);
    let (handle, view) = open_watching(cx, dir.path());
    settled(cx, &view).await;
    for round in 0..4 {
        // Clicks aimed at every row and its checkbox of this frame, delivered
        // the moment a rescan swaps the tree, before a frame is drawn for
        // the new one; the disk changes under them.
        let spots: Vec<_> = cx
            .update_window(handle, |_, window, cx| {
                window.render_frame(cx);
                let rows: Vec<_> = window
                    .find_all_by_role(gpui_kit::Role::TreeItem)
                    .iter()
                    .map(|row| (row.path().last().cloned(), row.bounds().center()))
                    .collect();
                rows.into_iter()
                    .flat_map(|(id, center)| {
                        let id = id.expect("a row has an id");
                        let check = window.within(id).find("check").bounds().center();
                        [center, check]
                    })
                    .collect()
            })
            .unwrap();
        let armed: Vec<_> = spots
            .into_iter()
            .map(|spot| click_when_the_tree_swaps(cx, handle, &view, spot))
            .collect();
        let scans = read(cx, &view, AppState::scans);
        // The last row goes and comes back: a click on it lands past the
        // end of the smaller tree.
        if round % 2 == 0 {
            std::fs::remove_file(dir.path().join("d.txt")).unwrap();
        } else {
            write(dir.path(), "d.txt", "d again");
        }
        until(cx, "the rescan lands", |cx| {
            read(cx, &view, |state| {
                state.scans() > scans && state.status() == ScanStatus::Idle
            })
        })
        .await;
        drop(armed);
    }
    // Whatever landed, the state is the disk's once it settles.
    settled(cx, &view).await;
    let mut on_disk: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    on_disk.sort();
    let mut shown = paths(cx, &view);
    shown.sort();
    assert_eq!(shown, on_disk);
}

#[gpui_kit::test]
fn a_watcher_that_cannot_start_shows_on_the_refresh_button(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing");
    let (handle, view) = open_watching(cx, &missing);
    let error = read(cx, &view, |state| {
        state.watch_error().map(ToString::to_string)
    });
    assert_eq!(error, Some(not_found()));
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let refresh = window.find("refresh");
        assert_eq!(refresh.label(), Some("Refresh"));
        let description = format!("Refresh. Changes on disk are not followed: {}", not_found());
        assert_eq!(refresh.description(), Some(description.as_str()));
    })
    .unwrap();

    // Once the folder exists, Refresh opens it and follows it.
    std::fs::create_dir(&missing).unwrap();
    write(&missing, "here.txt", "");
    cx.update_window(handle, |_, window, cx| window.click("refresh", cx))
        .unwrap();
    cx.run_until_parked();
    assert_eq!(read(cx, &view, |state| state.watch_error().cloned()), None);
    assert!(has(cx, &view, "here.txt"));
    // Followed again, the warning Refresh goes.
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("refresh").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn changes_during_a_scan_rescan_exactly_once_after_it(cx: &mut TestAppContext) {
    // No watcher: the changes are reported by hand, deterministically.
    let dir = folder(&[("a.txt", "a")]);
    let (_, view) = crate::open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    let state = crate::state(cx, &view);
    let scans = read(cx, &view, AppState::scans);

    // While nothing runs, a change rescans at once.
    state.update(cx, AppState::disk_changed);
    assert_eq!(read(cx, &view, AppState::scans), scans + 1);
    cx.run_until_parked();

    // A scan running: five changes arrive, then it lands; one more scan
    // follows, and nothing after it.
    write(dir.path(), "b.txt", "b");
    state.update(cx, AppState::refresh);
    for _ in 0..5 {
        state.update(cx, AppState::disk_changed);
    }
    assert_eq!(read(cx, &view, AppState::scans), scans + 2);
    cx.run_until_parked();
    assert_eq!(read(cx, &view, AppState::scans), scans + 3);
    assert!(has(cx, &view, "b.txt"));

    // A scan started after the changes covers them: nothing trails it.
    state.update(cx, AppState::disk_changed);
    state.update(cx, AppState::refresh);
    cx.run_until_parked();
    assert_eq!(read(cx, &view, AppState::scans), scans + 5);
}

// inotify and FSEvents report a rename of the watched root itself.
#[cfg(unix)]
#[gpui_kit::test]
async fn a_replaced_folder_still_reports_new_files(cx: &mut TestAppContext) {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("library");
    std::fs::create_dir(&root).unwrap();
    write(&root, "old.txt", "old");
    let (_, view) = open_watching(cx, &root);
    settled(cx, &view).await;
    std::fs::rename(&root, parent.path().join("previous")).unwrap();
    std::fs::create_dir(&root).unwrap();
    write(&root, "replacement.txt", "new");
    until(cx, "the replacement folder shows", |cx| {
        has(cx, &view, "replacement.txt")
    })
    .await;
    write(&root, "later.txt", "later");
    until(
        cx,
        "the replacement folder reports subsequent changes",
        |cx| has(cx, &view, "later.txt"),
    )
    .await;
}

#[gpui_kit::test]
async fn follow_folder_shows_new_files_in_stage_and_presentation(cx: &mut TestAppContext) {
    let dir = folder(&[("first.txt", "first")]);
    let (handle, view) = open_watching(cx, dir.path());
    caught_up(cx, &view, &[dir.path()]).await;

    let top = read(cx, &view, |state| {
        let tree = state.explorer().unwrap().tree();
        tree.hold(tree.folders().next().unwrap())
    });
    click(cx, handle, row(top));
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("folder-follow").visible());
    })
    .unwrap();
    click(cx, handle, "folder-follow");
    assert!(read(cx, &view, AppState::is_following_folder));

    write(dir.path(), "second.txt", "second body");
    until(cx, "follow shows the new file once settled", |cx| {
        current(cx, &view).as_deref() == Some("second.txt")
            && code(cx, handle).as_deref() == Some("second body")
    })
    .await;
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("stage-follow-active").visible());
    })
    .unwrap();

    let state = crate::state(cx, &view);
    state.update(cx, AppState::start_presenting);
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("stage-follow-active").is_none());
    })
    .unwrap();

    write(dir.path(), "third.txt", "third body");
    until(cx, "follow updates inside presentation", |cx| {
        read(cx, &view, AppState::is_presenting)
            && current(cx, &view).as_deref() == Some("third.txt")
            && code(cx, handle).as_deref() == Some("third body")
    })
    .await;

    state.update(cx, AppState::stop_presenting);
    cx.run_until_parked();
    click(cx, handle, "stage-follow-active");
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("stage-follow-active").is_none());
    })
    .unwrap();
    assert!(!read(cx, &view, AppState::is_following_folder));

    write(dir.path(), "fourth.txt", "fourth body");
    until(cx, "fourth file appears in tree", |cx| {
        has(cx, &view, "fourth.txt")
    })
    .await;
    pause(cx, Duration::from_millis(450)).await;
    assert_eq!(current(cx, &view).as_deref(), Some("third.txt"));
}

#[gpui_kit::test]
fn follow_folder_shows_active_indicator_in_image_hud_and_toggles_off(cx: &mut TestAppContext) {
    let dir = folder(&[("first.png", "")]);
    write(dir.path(), "first.png", crate::stage::png(64, 48));
    let (handle, view) = crate::open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    let top = read(cx, &view, |state| {
        let tree = state.explorer().unwrap().tree();
        tree.hold(tree.folders().next().unwrap())
    });
    click(cx, handle, row(top));
    click(cx, handle, "folder-follow");

    write(dir.path(), "second.png", crate::stage::png(64, 48));
    let state = crate::state(cx, &view);
    state.update(cx, AppState::disk_changed);
    cx.run_until_parked();
    cx.executor().advance_clock(viewer::FOLLOW_SETTLE_DELAY);
    cx.run_until_parked();

    assert_eq!(current(cx, &view).as_deref(), Some("second.png"));
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("image-hud").visible());
        assert!(window.find("stage-follow-active").visible());
    })
    .unwrap();

    click(cx, handle, "stage-follow-active");
    assert!(!read(cx, &view, AppState::is_following_folder));
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("stage-follow-active").is_none());
    })
    .unwrap();
}

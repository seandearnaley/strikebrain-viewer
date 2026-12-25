use std::path::{MAIN_SEPARATOR_STR, Path};

use gpui_kit::component::input::Undo;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Role, TestAppContext};
use sha2::Digest as _;
use viewer::keys::{ExpandAll, MoveTo};
use viewer::{Launch, ModelProfile, Session};

use crate::{click, dispatch, node_at, open_app_with_session, press, row};

fn rel(parts: &[&str]) -> String {
    parts.join(MAIN_SEPARATOR_STR)
}

fn seed_vectors(store: &Path, root: &Path, files: &[(&[&str], usize, f32, usize)]) {
    const WIDTH: usize = 256;
    let profile = ModelProfile::BalancedQ8;
    let revision: String = profile.revision().chars().take(8).collect();
    let indexes = store.join(format!(
        "indexes/gguf-{}-{revision}-{WIDTH}-v4",
        profile.id()
    ));
    std::fs::create_dir_all(&indexes).expect("create indexes dir");
    let key = hex::encode(sha2::Sha256::digest(root.as_os_str().as_encoded_bytes()));
    let db = rusqlite::Connection::open(indexes.join(format!("{key}.sqlite"))).expect("open db");
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS files(
             path TEXT PRIMARY KEY,
             size INTEGER NOT NULL,
             mtime INTEGER NOT NULL,
             media_kind INTEGER NOT NULL,
             audio_vec INTEGER NOT NULL,
             vision_tokens INTEGER,
             vectors BLOB NOT NULL,
             spans_ms BLOB
         ) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS index_meta(
             key TEXT PRIMARY KEY,
             value TEXT NOT NULL
         ) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS source(
             id INTEGER PRIMARY KEY,
             name TEXT NOT NULL
         );",
    )
    .expect("create schema");
    for (k, v) in [
        ("profile_id", profile.id().to_owned()),
        ("revision", profile.revision().to_owned()),
        ("dim", WIDTH.to_string()),
        ("schema_version", "3".to_owned()),
    ] {
        db.execute("INSERT OR REPLACE INTO index_meta VALUES(?, ?)", [k, &v])
            .expect("insert meta");
    }
    db.execute(
        "INSERT OR REPLACE INTO source VALUES(1, ?)",
        [root.to_string_lossy().as_ref()],
    )
    .expect("insert source");

    for &(parts, axis, primary, axis_b) in files {
        let mut vec = [half::f16::ZERO; WIDTH];
        let secondary = (1.0 - primary * primary).max(0.0).sqrt();
        vec[axis] = half::f16::from_f32(primary);
        vec[axis_b] = half::f16::from_f32(secondary);
        let bytes: Vec<u8> = vec.iter().flat_map(|v| v.to_le_bytes()).collect();
        db.execute(
            "INSERT OR REPLACE INTO files(path, size, mtime, media_kind, audio_vec, vectors)
             VALUES(?, 128, 1, 1, 0, ?)",
            rusqlite::params![rel(parts), bytes],
        )
        .expect("insert file");
    }
}

#[gpui_kit::test]
fn semantic_move_dialog_ranks_matching_folder_first_moves_on_enter_and_undoes(
    cx: &mut TestAppContext,
) {
    let downloads_dir = crate::folder(&[("new_portrait.png", "portrait")]);
    let art_dir = crate::folder(&[
        ("Portraits/p1.png", "p1"),
        ("Portraits/p2.png", "p2"),
        ("Portraits/p3.png", "p3"),
        ("Landscapes/l1.png", "l1"),
        ("Landscapes/l2.png", "l2"),
    ]);
    let downloads = explorer::canonical(downloads_dir.path()).unwrap();
    let art = explorer::canonical(art_dir.path()).unwrap();
    let search_dir = tempfile::tempdir().unwrap();

    seed_vectors(
        search_dir.path(),
        &downloads,
        &[(&["new_portrait.png"], 0, 0.99, 1)],
    );
    seed_vectors(
        search_dir.path(),
        &art,
        &[
            (&["Portraits", "p1.png"], 0, 0.98, 1),
            (&["Portraits", "p2.png"], 0, 0.96, 2),
            (&["Portraits", "p3.png"], 0, 0.97, 3),
            (&["Landscapes", "l1.png"], 12, 0.99, 13),
            (&["Landscapes", "l2.png"], 12, 0.98, 14),
        ],
    );

    let (window, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![downloads.clone(), art.clone()]),
        Session {
            search_dir: Some(search_dir.path().to_owned()),
            indexing_paused: true,
            ..Session::default()
        },
    );

    dispatch(cx, window, ExpandAll);
    let src_path = downloads.join("new_portrait.png");
    let src_row = node_at(cx, &view, &src_path);
    click(cx, window, row(src_row));
    dispatch(cx, window, MoveTo);
    cx.run_until_parked();

    let art_name = art.file_name().unwrap().to_string_lossy().into_owned();
    let expected_top = format!("Portraits · {art_name}");
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find("move-to-dialog").visible());
        assert_eq!(w.find("move-status-summary").label(), Some("1 suggested"));
        assert_eq!(
            w.find(("move-dest", 0usize)).label(),
            Some(expected_top.as_str())
        );
    })
    .unwrap();

    press(cx, window, "enter");
    cx.run_until_parked();

    let moved_path = art.join("Portraits").join("new_portrait.png");
    assert!(!src_path.exists());
    assert!(moved_path.exists());

    dispatch(cx, window, Undo);
    cx.run_until_parked();
    assert!(src_path.exists());
    assert!(!moved_path.exists());
}

#[gpui_kit::test]
fn selection_bar_batch_move_updates_recent_destinations_and_filters_folders(
    cx: &mut TestAppContext,
) {
    let dir = crate::folder(&[
        ("Inbox/one.txt", "1"),
        ("Inbox/two.txt", "2"),
        ("Inbox/three.txt", "3"),
        ("Alpha/a.txt", "a"),
        ("Beta/b.txt", "b"),
    ]);
    let root = explorer::canonical(dir.path()).unwrap();
    let (window, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![root.clone()]),
        Session {
            indexing_paused: true,
            ..Session::default()
        },
    );

    dispatch(cx, window, ExpandAll);
    let one = node_at(cx, &view, &root.join("Inbox").join("one.txt"));
    let two = node_at(cx, &view, &root.join("Inbox").join("two.txt"));
    for item in [one, two] {
        cx.update_window(window, |_, w, cx| {
            w.within(row(item)).click("check", cx);
        })
        .unwrap();
    }
    cx.run_until_parked();

    click(cx, window, "selection-move");
    cx.run_until_parked();
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find("move-to-dialog").visible());
        w.input("beta", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("move-status-summary").label(), Some("1 folder"));
        assert!(w.find(("move-dest", 0usize)).visible());
        assert!(w.try_find(("move-dest", 1usize)).is_none());
    })
    .unwrap();

    press(cx, window, "enter");
    cx.run_until_parked();
    assert!(root.join("Beta").join("one.txt").exists());
    assert!(root.join("Beta").join("two.txt").exists());
    assert!(!root.join("Inbox").join("one.txt").exists());
    assert!(!root.join("Inbox").join("two.txt").exists());

    let three = node_at(cx, &view, &root.join("Inbox").join("three.txt"));
    click(cx, window, row(three));
    dispatch(cx, window, MoveTo);
    cx.run_until_parked();
    let root_name = root.file_name().unwrap().to_string_lossy().into_owned();
    let expected_recent = format!("Beta · {root_name}");
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(
            w.find(("move-dest", 0usize)).label(),
            Some(expected_recent.as_str())
        );
    })
    .unwrap();

    press(cx, window, "down");
    press(cx, window, "enter");
    cx.run_until_parked();
    assert!(!root.join("Inbox").join("three.txt").exists());
    assert!(
        root.join("three.txt").exists() || root.join("Alpha").join("three.txt").exists(),
        "down + enter moved three.txt to the second candidate folder"
    );
}

#[gpui_kit::test]
fn move_dialog_maintains_constant_height_when_filtering_and_clearing(cx: &mut TestAppContext) {
    let dir = crate::folder(&[
        ("Inbox/pic.png", "pic"),
        ("Portraits/a.png", "a"),
        ("Landscapes/b.png", "b"),
        ("Videos/c.mp4", "c"),
    ]);
    let root = explorer::canonical(dir.path()).unwrap();
    let (window, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![root.clone()]),
        Session {
            indexing_paused: true,
            ..Session::default()
        },
    );

    dispatch(cx, window, ExpandAll);
    let pic = node_at(cx, &view, &root.join("Inbox").join("pic.png"));
    click(cx, window, row(pic));
    dispatch(cx, window, MoveTo);
    cx.run_until_parked();

    let height_of = |cx: &mut TestAppContext| {
        cx.update_window(window, |_, w, cx| {
            w.render_frame(cx);
            w.find("move-to-dialog").bounds().size.height
        })
        .unwrap()
    };

    let h_initial = height_of(cx);

    cx.update_window(window, |_, w, cx| {
        w.input("zzz-no-match", cx);
    })
    .unwrap();
    cx.run_until_parked();
    let h_empty = height_of(cx);
    cx.update_window(window, |_, w, _| {
        assert!(w.find("move-destinations-empty").visible());
    })
    .unwrap();

    let select_all = if cfg!(target_os = "macos") {
        "cmd-a"
    } else {
        "ctrl-a"
    };
    cx.update_window(window, |_, w, cx| {
        w.press(select_all, cx);
        w.press("backspace", cx);
        w.input("port", cx);
    })
    .unwrap();
    cx.run_until_parked();
    let h_single = height_of(cx);

    assert_eq!(h_initial, h_empty);
    assert_eq!(h_empty, h_single);
}

#[gpui_kit::test]
fn move_dialog_exposes_selected_option_and_active_destination_to_a11y(cx: &mut TestAppContext) {
    let dir = crate::folder(&[
        ("Inbox/pic.png", "pic"),
        ("Alpha/a.png", "a"),
        ("Beta/b.png", "b"),
    ]);
    let root = explorer::canonical(dir.path()).unwrap();
    let (window, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![root.clone()]),
        Session {
            indexing_paused: true,
            ..Session::default()
        },
    );

    dispatch(cx, window, ExpandAll);
    let pic = node_at(cx, &view, &root.join("Inbox").join("pic.png"));
    click(cx, window, row(pic));
    dispatch(cx, window, MoveTo);
    cx.run_until_parked();

    let first_label = cx
        .update_window(window, |_, w, cx| {
            w.render_frame(cx);
            assert_eq!(
                w.find("move-destinations-listbox").role(),
                Some(Role::ListBox)
            );
            let row0 = w.find(("move-dest", 0usize));
            let row1 = w.find(("move-dest", 1usize));
            assert_eq!(row0.role(), Some(Role::ListBoxOption));
            assert_eq!(row0.selected(), Some(true));
            assert_eq!(row1.selected(), Some(false));
            row0.label().unwrap().to_owned()
        })
        .unwrap();

    press(cx, window, "down");
    cx.run_until_parked();

    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        let row0 = w.find(("move-dest", 0usize));
        let row1 = w.find(("move-dest", 1usize));
        assert_eq!(row0.selected(), Some(false));
        assert_eq!(row1.selected(), Some(true));
        let second_label = row1.label().unwrap().to_owned();
        assert_ne!(first_label, second_label);
        let input = w.find("move-filter-input");
        assert!(
            input
                .label()
                .is_some_and(|label| label.contains(&second_label)),
            "expected filter input accessible label to name active destination {second_label:?}, got {:?}",
            input.label()
        );
    })
    .unwrap();
}

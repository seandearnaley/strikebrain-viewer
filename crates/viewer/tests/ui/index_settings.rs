use std::collections::BTreeMap;
use std::path::Path;

use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, ElementId, TestAppContext};
use sha2::Digest as _;
use viewer::{FolderIndexPolicy, Launch, ModelProfile, SAVE_DELAY, Session, StageView, StateStore};

use crate::{choose_popup_item, click, clipboard, open_app_with_session, read, row};

fn install_sparse_balanced_model(store: &Path) {
    let dir = store.join("gguf-q8-6ea3e3a3");
    std::fs::create_dir_all(&dir).expect("create model dir");
    std::fs::File::create(dir.join("embeddinggemma-2-Q8_0.gguf"))
        .expect("create model file")
        .set_len(309_855_456)
        .expect("set sparse model length");
}

fn seed_index_db(
    store: &Path,
    root: &Path,
    indexed_files: &[(&str, i64)],
    failures: &[(&str, i64, &str)],
) {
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
         CREATE TABLE IF NOT EXISTS failed_files(
             path TEXT PRIMARY KEY,
             size INTEGER NOT NULL,
             mtime INTEGER NOT NULL,
             media_kind INTEGER NOT NULL,
             reason TEXT NOT NULL,
             app_version TEXT NOT NULL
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
    let zeros = vec![0_u8; WIDTH * 2];
    for &(rel, kind) in indexed_files {
        db.execute(
            "INSERT OR REPLACE INTO files(path, size, mtime, media_kind, audio_vec, vectors)
             VALUES(?, 128, 1, ?, 0, ?)",
            rusqlite::params![rel, kind, &zeros],
        )
        .expect("insert file");
    }
    for &(rel, kind, reason) in failures {
        db.execute(
            "INSERT OR REPLACE INTO failed_files(path, size, mtime, media_kind, reason, app_version)
             VALUES(?, 128, 1, ?, ?, ?)",
            rusqlite::params![rel, kind, reason, env!("CARGO_PKG_VERSION")],
        )
        .expect("insert failure");
    }
}

fn sample_issue_failures() -> &'static [(&'static str, i64, &'static str)] {
    &[
        ("locked.md", 0, "Permission denied (os error 13)"),
        (
            "a.png",
            1,
            "Identify image format: The image format could not be determined",
        ),
        (
            "b.png",
            1,
            "Identify image format: The image format could not be determined",
        ),
        (
            "c.tiff",
            1,
            "The encoder or decoder for Tiff does not support the color type `Unknown(0)`",
        ),
        (
            "clip.mp4",
            3,
            "probe video container: no suitable format reader found",
        ),
        (".localized", 0, "Empty text file"),
        ("sean.streamdeckprofile", 0, "Unsupported binary file"),
        ("Game.app/Contents/Resources/shortcut.icns", 1, "bad icon"),
    ]
}

#[gpui_kit::test]
fn folders_tab_persists_modality_toggles_auto_switch_and_subfolder_exclusions(
    cx: &mut TestAppContext,
) {
    let art = crate::folder(&[
        ("CLASSIC/SteamLibrary/sprite.png", "png"),
        ("renders/hero.png", "png"),
        ("renders/hero_settings.txt", "prompt"),
    ]);
    let root = explorer::canonical(art.path()).unwrap();
    let search_dir = tempfile::tempdir().unwrap();
    install_sparse_balanced_model(search_dir.path());
    seed_index_db(search_dir.path(), &root, &[("renders/hero.png", 1)], &[]);

    let state_dir = tempfile::tempdir().unwrap();
    let state_path = state_dir.path().join("state.json");
    let store = StateStore::at(state_path.clone());

    let (window, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![root.clone()]),
        Session {
            search_dir: Some(search_dir.path().to_owned()),
            store: Some(store),
            indexing_paused: true,
            ..Session::default()
        },
    );

    crate::dispatch(cx, window, viewer::keys::ExpandAll);
    let steam_row = crate::node(cx, &view, "CLASSIC/SteamLibrary");
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        w.right_click(row(steam_row), cx);
    })
    .unwrap();
    cx.run_until_parked();
    choose_popup_item(cx, window, "Exclude from Index");

    click(cx, window, "index-settings");
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find("library-source-0").visible());
        assert!(w.find(("include-subfolder", 0usize)).visible());
        assert_eq!(
            w.find(("include-subfolder", 0usize)).label(),
            Some("CLASSIC/SteamLibrary ×")
        );
    })
    .unwrap();

    click(cx, window, ("folder-kind-text", 0usize));
    click(cx, window, ("folder-kind-audio", 0usize));
    click(cx, window, ("folder-auto", 0usize));
    cx.executor().advance_clock(SAVE_DELAY);
    cx.run_until_parked();

    let saved = StateStore::at(state_path.clone()).load().unwrap();
    assert_eq!(
        saved.folder_index_policies.get(&root),
        Some(&FolderIndexPolicy {
            enabled: false,
            images: true,
            audio: false,
            video: true,
            text: false,
            excluded_subfolders: vec!["CLASSIC/SteamLibrary".into()],
        })
    );

    click(cx, window, ("include-subfolder", 0usize));
    cx.executor().advance_clock(SAVE_DELAY);
    cx.run_until_parked();
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find(("include-subfolder", 0usize)).is_none());
    })
    .unwrap();
    let saved_after = StateStore::at(state_path).load().unwrap();
    assert_eq!(
        saved_after
            .folder_index_policies
            .get(&root)
            .unwrap()
            .excluded_subfolders,
        Vec::<String>::new()
    );
}

#[gpui_kit::test]
fn issues_tab_filters_legacy_noise_groups_by_severity_and_category_and_copies_report(
    cx: &mut TestAppContext,
) {
    let dir = crate::folder(&[
        ("notes.md", "# Notes"),
        ("locked.md", "secret"),
        ("a.png", "bad"),
        ("b.png", "bad"),
        ("c.tiff", "bad"),
        ("clip.mp4", "bad"),
    ]);
    let root = explorer::canonical(dir.path()).unwrap();
    let search_dir = tempfile::tempdir().unwrap();
    install_sparse_balanced_model(search_dir.path());
    seed_index_db(
        search_dir.path(),
        &root,
        &[("notes.md", 0)],
        sample_issue_failures(),
    );

    let (window, _) = open_app_with_session(
        cx,
        Launch::Folders(vec![root]),
        Session {
            search_dir: Some(search_dir.path().to_owned()),
            indexing_paused: true,
            ..Session::default()
        },
    );

    click(cx, window, "index-settings");
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(
            w.find(("folder-issues", 0usize)).label(),
            Some("1 error · 4 warnings")
        );
    })
    .unwrap();

    click(cx, window, ("folder-issues", 0usize));
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find("index-issues-panel").visible());
        assert_eq!(
            w.find(("issue-row", 0usize)).label(),
            Some("Permission denied · locked.md")
        );
        assert!(w.find(("issue-row", 4usize)).visible());
        assert!(w.try_find(("issue-row", 5usize)).is_none());
    })
    .unwrap();

    click(cx, window, "issues-sev-errors");
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(
            w.find(("issue-row", 0usize)).label(),
            Some("Permission denied · locked.md")
        );
        assert!(w.try_find(("issue-row", 1usize)).is_none());
    })
    .unwrap();

    click(cx, window, "issues-sev-warnings");
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(
            w.find(("issues-category", 0usize)).label(),
            Some("Unreadable image · 2")
        );
    })
    .unwrap();

    click(cx, window, ("issues-category", 0usize));
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(
            w.find(("issue-row", 0usize)).label(),
            Some("Unreadable or corrupt image · a.png")
        );
        assert_eq!(
            w.find(("issue-row", 1usize)).label(),
            Some("Unreadable or corrupt image · b.png")
        );
        assert!(w.try_find(("issue-row", 2usize)).is_none());
    })
    .unwrap();

    click(cx, window, "issues-copy-report");
    let copied = clipboard(cx).unwrap();
    assert!(copied.contains("Warning\tUnreadable image\t"), "{copied}");
    assert!(copied.contains("a.png"), "{copied}");
    assert!(copied.contains("b.png"), "{copied}");
    assert!(!copied.contains("locked.md"), "{copied}");
}

#[gpui_kit::test]
fn issues_tab_opens_file_in_stage_and_retries_folder(cx: &mut TestAppContext) {
    let dir = crate::folder(&[("notes.md", "# Notes"), ("a.png", "bad")]);
    let root = explorer::canonical(dir.path()).unwrap();
    let search_dir = tempfile::tempdir().unwrap();
    install_sparse_balanced_model(search_dir.path());
    seed_index_db(
        search_dir.path(),
        &root,
        &[("notes.md", 0)],
        &[(
            "a.png",
            1,
            "Identify image format: The image format could not be determined",
        )],
    );

    let (window, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![root]),
        Session {
            search_dir: Some(search_dir.path().to_owned()),
            indexing_paused: true,
            ..Session::default()
        },
    );

    click(cx, window, "index-settings");
    click(cx, window, ("folder-issues", 0usize));
    click(cx, window, ("issue-open", 0usize));
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("search-storage").is_none());
    })
    .unwrap();
    assert_eq!(
        read(cx, &view, viewer::AppState::stage_view),
        StageView::FolderFile
    );
    assert_eq!(
        crate::current(cx, &view),
        Some(crate::node(cx, &view, "a.png"))
    );

    click(cx, window, "index-settings");
    click(cx, window, ("folder-issues", 0usize));
    click(cx, window, "issues-retry-all");
    cx.run_until_parked();
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find("index-issues-empty").visible());
    })
    .unwrap();
}

#[gpui_kit::test]
fn dialog_maintains_constant_height_across_all_three_tabs(cx: &mut TestAppContext) {
    let dir = crate::folder(&[("a.png", "bad"), ("notes.md", "hello")]);
    let root = explorer::canonical(dir.path()).unwrap();
    let search_dir = tempfile::tempdir().unwrap();
    install_sparse_balanced_model(search_dir.path());
    seed_index_db(
        search_dir.path(),
        &root,
        &[("notes.md", 0)],
        &[("a.png", 1, "Identify image format: unknown")],
    );

    let (window, _) = open_app_with_session(
        cx,
        Launch::Folders(vec![root]),
        Session {
            search_dir: Some(search_dir.path().to_owned()),
            indexing_paused: true,
            folder_index_policies: BTreeMap::new(),
            ..Session::default()
        },
    );

    click(cx, window, "index-settings");
    let mut heights = Vec::new();
    for tab in [0usize, 1, 2, 0] {
        cx.update_window(window, |_, w, cx| {
            w.render_frame(cx);
            w.within("index-settings-tabs")
                .click(ElementId::from(tab), cx);
        })
        .unwrap();
        cx.run_until_parked();
        let height = cx
            .update_window(window, |_, w, cx| {
                w.render_frame(cx);
                w.find("search-storage").bounds().size.height
            })
            .unwrap();
        heights.push(height);
    }
    assert_eq!(heights[0], heights[1]);
    assert_eq!(heights[1], heights[2]);
    assert_eq!(heights[2], heights[3]);
}

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use explorer::{Direction, Explorer, KindFilter, SavedFolder, SavedSelection, Sort, SortKey, Tree};
use gpui_kit::{Bounds, WindowBounds, point, px, size};

use super::{
    APP_ID, FolderSnapshot, Saved, SavedView, SavedWindow, Snapshot, SnapshotView, StateStore,
    decode, encode, fit, plan_launch, resolve, split_app_id,
};
use crate::state::{Launch, StageView};

mod two_copies;

/// `text` with each path that starts at `/` made absolute here: as it is on
/// Unix, on drive `C:` on Windows, where a path needs a drive to be absolute
/// and the saved state keeps only absolute paths.
fn absolute(text: &str) -> String {
    if cfg!(windows) {
        text.replace("\"/", "\"C:/")
    } else {
        text.to_owned()
    }
}

/// The path `path`, which starts at `/`, made absolute here, as
/// [`absolute`] does.
fn at(path: &str) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(format!("C:{path}"))
    } else {
        PathBuf::from(path)
    }
}

/// One folder's part, with open folders and checks.
fn saved_folder(path: PathBuf) -> SavedFolder {
    SavedFolder {
        path,
        open: vec![String::new(), "src".into(), "src/app".into()],
        selection: SavedSelection {
            folders: vec!["docs".into()],
            files: vec!["README.md".into(), "src/main.rs".into()],
        },
    }
}

/// A state with every field away from its default: `root` and a second
/// folder inside it.
fn full(root: &Path) -> Saved {
    Saved {
        view: SavedView {
            folders: vec![
                saved_folder(root.to_owned()),
                SavedFolder {
                    path: root.join("second"),
                    ..SavedFolder::default()
                },
            ],
            show_ignored: true,
            current: Some(root.join("src/main.rs")),
            query: "main -test".into(),
            kind: KindFilter::Text,
            sort: Sort {
                key: SortKey::Size,
                direction: Direction::Descending,
            },
            top_row: Some(root.join("src/app")),
            view: StageView::Gallery,
            folder_layout: crate::FolderLayout::List,
            tile_size: Some(240.0),
            tile_crop: crate::TileCrop::Fill,
        },
        explorer_width: Some(412.5),
        explorer_hidden: true,
        window: Some(SavedWindow {
            bounds: WindowBounds::Fullscreen(Bounds::new(
                point(px(40.), px(60.)),
                size(px(1200.), px(800.)),
            )),
            display: Some("4A1B".into()),
        }),
        indexing_paused: true,
        model_profile: Some(crate::ModelProfile::FullBf16),
        compute_mode: crate::ComputeMode::Cpu,
        indexing_resources: crate::IndexingResources::Low,
        media_indexing: crate::MediaIndexing::Disabled,
        vision_detail: crate::VisionDetail::Detailed,
        check_updates: false,
        last_update_check: Some(1_764_158_400),
        appearance: crate::Appearance::Dark,
        smart_views: vec![super::SavedSmartView {
            id: "sv-sunset".into(),
            name: "Golden Sunset".into(),
            query: "sunset".into(),
            seeds: vec![
                super::SavedSeed {
                    path: root.join("src/main.rs"),
                    polarity: crate::SeedPolarity::Positive,
                },
                super::SavedSeed {
                    path: root.join("second"),
                    polarity: crate::SeedPolarity::Negative,
                },
            ],
            kind: KindFilter::Images,
            scope: Some(root.to_owned()),
            mode: crate::SearchMode::Semantic,
            sensitivity: crate::Sensitivity::Strict,
        }],
        concepts: vec![super::SavedConcept {
            id: "concept-warm".into(),
            name: "Warm".into(),
            positives: vec![root.join("src/main.rs")],
            negatives: vec![root.join("second")],
            weights: vec![0.25_f32; crate::search::backend::WIDTH],
            bias: -0.5,
            example_vectors: std::collections::BTreeMap::from([(
                root.join("src/main.rs"),
                vec![0.5_f32; crate::search::backend::WIDTH],
            )]),
        }],
        folder_index_policies: std::collections::BTreeMap::from([(
            root.to_owned(),
            crate::FolderIndexPolicy {
                enabled: true,
                images: true,
                audio: false,
                video: true,
                text: false,
                excluded_subfolders: vec!["SteamLibrary".into()],
            },
        )]),
        welcome_tips: crate::WelcomeTips::Hidden,
        mcp_mode: crate::McpAccessMode::UiControl,
    }
}

#[test]
fn a_state_survives_the_trip_through_json() {
    let root = at("/projects/demo");
    let saved = full(&root);
    let bytes = encode(&saved).unwrap();
    assert_eq!(decode(&bytes), Some(saved));
    let text = String::from_utf8(bytes).unwrap();
    assert!(text.contains("\"version\": 3"), "{text}");
    assert!(text.contains("\"kind\": \"text\""), "{text}");
    // Paths are saved whole, as JSON strings.
    let json = |path: PathBuf| serde_json::to_string(&path).unwrap();
    let second = json(root.join("second"));
    assert!(text.contains(&format!("\"root\": {second}")), "{text}");
    let app = json(root.join("src/app"));
    assert!(
        text.contains(&format!("\"first_visible_row\": {app}")),
        "{text}"
    );
    assert!(text.contains("\"view\": \"gallery\""), "{text}");
    assert!(text.contains("\"explorer_hidden\": true"), "{text}");
    assert!(text.contains("\"check_updates\": false"), "{text}");
    assert!(
        text.contains(r#""content_indexing": "on_demand""#),
        "{text}"
    );
    assert!(text.contains("\"last_update_check\": 1764158400"), "{text}");
    assert!(text.contains("\"tile_size\": 240.0"), "{text}");
    assert!(text.contains("\"tile_crop\": \"fill\""), "{text}");
    assert!(text.contains("\"compute_mode\": \"cpu\""), "{text}");
    assert!(text.contains("\"indexing_resources\": \"low\""), "{text}");
    assert!(text.contains("\"media_indexing\": \"disabled\""), "{text}");
    assert!(text.contains("\"vision_detail\": \"detailed\""), "{text}");
    assert!(text.contains("\"excluded_subfolders\""), "{text}");
    assert!(text.contains("\"SteamLibrary\""), "{text}");
    assert!(text.contains("\"welcome_tips\": \"hidden\""), "{text}");
}

#[test]
fn updates_are_checked_for_until_that_is_turned_off() {
    assert!(Saved::default().check_updates);
    let off = Saved {
        check_updates: false,
        ..Saved::default()
    };
    assert!(!decode(&encode(&off).unwrap()).unwrap().check_updates);
}

#[test]
fn a_hidden_explorer_is_saved_and_read_back() {
    let saved = Saved {
        explorer_hidden: true,
        ..Saved::default()
    };
    let back = decode(&encode(&saved).unwrap()).unwrap();
    assert!(back.explorer_hidden);
}

#[test]
fn every_way_the_stage_shows_what_it_does_is_saved_except_a_search() {
    for (shown, saved_as) in [
        (StageView::File, StageView::File),
        (StageView::Gallery, StageView::Gallery),
        (StageView::Folder, StageView::Folder),
        (StageView::FolderFile, StageView::FolderFile),
        (StageView::Search, StageView::File),
    ] {
        let mut saved = Saved::default();
        saved.view.current = Some(at("/p/docs"));
        saved.view.view = shown;
        let back = decode(&encode(&saved).unwrap()).unwrap().view;
        assert_eq!((back.view, back.current), (saved_as, saved.view.current));
    }
}

#[test]
fn an_empty_state_survives_too() {
    let saved = Saved::default();
    assert_eq!(decode(&encode(&saved).unwrap()), Some(saved));
}

/// Linux names a file with any bytes. One folder JSON cannot hold must not
/// stop the rest from being saved.
#[cfg(unix)]
#[test]
fn a_path_that_is_not_utf_8_is_left_out_and_the_rest_is_saved() {
    use std::os::unix::ffi::OsStrExt as _;

    let odd = Path::new(std::ffi::OsStr::from_bytes(b"/odd-\xff")).to_owned();
    let mut saved = full(Path::new("/work"));
    let folders = saved.view.folders.clone();
    saved.view.folders.insert(1, saved_folder(odd.clone()));
    saved.view.current = Some(odd.join("a.txt"));
    saved.view.top_row = Some(odd.clone());
    let seed = super::SavedSeed {
        path: odd.join("a.png"),
        polarity: crate::SeedPolarity::Positive,
    };
    let kept = saved.smart_views[0].seeds.clone();
    saved.smart_views[0].seeds.push(seed.clone());
    saved.smart_views[0].scope = Some(odd);
    saved.smart_views.push(super::SavedSmartView {
        id: "sv-only-an-odd-seed".into(),
        seeds: vec![seed],
        ..super::SavedSmartView::default()
    });

    let back = decode(&encode(&saved).unwrap()).unwrap();
    assert_eq!(back.view.folders, folders);
    assert_eq!((back.view.current, back.view.top_row), (None, None));
    assert_eq!(back.view.query, saved.view.query);
    assert_eq!(back.smart_views.len(), 1, "one with nothing left is not");
    assert_eq!(back.smart_views[0].seeds, kept);
    assert_eq!(back.smart_views[0].scope, None);
}

#[test]
fn a_file_that_is_not_a_state_of_a_known_version_is_ignored() {
    let ok = encode(&full(Path::new("/p"))).unwrap();
    let newer = String::from_utf8(ok.clone())
        .unwrap()
        .replace("\"version\": 3", "\"version\": 4");
    let older = newer.replace("\"version\": 4", "\"version\": 2");
    for bytes in [
        &b""[..],
        b"{",
        b"[]",
        b"null",
        b"{}",
        b"{\"version\": 3, \"kind\": 3}",
        b"{\"version\": 3, \"folders\": 3}",
        b"\xff\xfe",
        newer.as_bytes(),
        older.as_bytes(),
    ] {
        assert_eq!(decode(bytes), None, "{}", String::from_utf8_lossy(bytes));
    }
    // Values that cannot be used are dropped, not trusted.
    let sparse = br#"{"version": 3, "folders": [{"root": "relative/path"}], "current": "a.txt", "first_visible_row": "b", "explorer_width": -3, "window": {"state": "windowed", "x": 0, "y": 0, "width": 0, "height": 10, "display": null}, "future": true}"#;
    assert_eq!(decode(sparse), Some(Saved::default()));
}

#[test]
fn the_store_writes_atomically_and_reads_back() {
    let dir = tempfile::tempdir().unwrap();
    let store = StateStore::at(dir.path().join("nested/state.json"));
    assert_eq!(store.load(), None);
    let saved = full(dir.path());
    let ticket = store.ticket();
    assert!(store.write(ticket, &saved).unwrap());
    assert_eq!(store.load(), Some(saved.clone()));
    // Only the file itself is left: the temporary was renamed over it.
    assert_eq!(names_in(&dir.path().join("nested")), ["state.json"]);
    assert_eq!(store.path(), dir.path().join("nested/state.json"));
}

#[test]
fn the_store_skips_an_unchanged_state_and_a_save_overtaken_by_a_later_one() {
    let dir = tempfile::tempdir().unwrap();
    let store = StateStore::at(dir.path().join("state.json"));
    let first = full(dir.path());
    let (old, new) = (store.ticket(), store.ticket());
    let mut second = first.clone();
    second.view.query = "later".into();
    assert!(store.write(new, &second).unwrap());
    // The earlier save lands after the later one: dropped.
    assert!(!store.write(old, &first).unwrap());
    assert_eq!(store.load().unwrap().view.query, "later");
    // The same state again is not written.
    assert!(!store.write(store.ticket(), &second).unwrap());
    // A clone shares the bookkeeping.
    let clone = store.clone();
    assert!(!clone.write(old, &first).unwrap());
}

#[test]
fn a_store_that_cannot_write_reports_it() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("file"), "").unwrap();
    let store = StateStore::at(dir.path().join("file/state.json"));
    let err = store.write(store.ticket(), &Saved::default()).unwrap_err();
    assert_ne!(err.to_string(), "");
}

/// What is in `folder`, by name, in order, excluding the cross-process lock file.
fn names_in(folder: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name != ".state.json.lock")
        .collect();
    names.sort_unstable();
    names
}

#[test]
fn unknown_enum_values_fall_back_to_defaults_and_keep_the_rest() {
    let future = absolute(
        r#"{
            "version": 3,
            "folders": [{"root": "/work"}],
            "query": "keep-me",
            "folder_layout": "a-layout-of-a-newer-build",
            "tile_crop": "smart-crop",
            "kind": "holograms",
            "view": "split-pane",
            "sort": {"key": "modified", "direction": "random"},
            "content_indexing": "scheduled",
            "model_profile": "ultra-fp64",
            "compute_mode": "npu",
            "indexing_resources": "turbo",
            "media_indexing": "selective",
            "vision_detail": "extreme",
            "appearance": "oled",
            "window": {"state": "tiled", "x": 10, "y": 20, "width": 900, "height": 600, "display": null},
            "smart_views": [{
                "id": "sv-1",
                "name": "Future View",
                "query": "ocean",
                "kind": "holograms",
                "mode": "neural",
                "sensitivity": "custom",
                "seeds": [{"path": "/work/a.png", "polarity": "neutral"}]
            }]
        }"#,
    );
    let saved = decode(future.as_bytes()).expect("unknown enum strings must not drop the session");
    assert_eq!(saved.view.folders.len(), 1);
    assert_eq!(saved.view.folders[0].path, at("/work"));
    assert_eq!(saved.view.query, "keep-me");
    assert_eq!(saved.view.folder_layout, crate::FolderLayout::default());
    assert_eq!(saved.view.tile_crop, crate::TileCrop::default());
    assert_eq!(saved.view.kind, KindFilter::All);
    assert_eq!(saved.view.view, StageView::File);
    assert_eq!(saved.view.sort, Sort::default());
    assert!(!saved.indexing_paused);
    assert_eq!(saved.model_profile, None);
    assert_eq!(saved.compute_mode, crate::ComputeMode::Auto);
    assert_eq!(saved.indexing_resources, crate::IndexingResources::Balanced);
    assert_eq!(saved.media_indexing, crate::MediaIndexing::Enabled);
    assert_eq!(saved.vision_detail, crate::VisionDetail::Balanced);
    assert_eq!(saved.appearance, crate::Appearance::System);
    assert!(matches!(
        saved.window.as_ref().map(|w| w.bounds),
        Some(WindowBounds::Windowed(_))
    ));
    assert_eq!(saved.smart_views.len(), 1);
    assert_eq!(saved.smart_views[0].mode, crate::SearchMode::Hybrid);
    assert_eq!(
        saved.smart_views[0].sensitivity,
        crate::Sensitivity::Balanced
    );
    assert_eq!(
        saved.smart_views[0].seeds[0].polarity,
        crate::SeedPolarity::Positive
    );
}

#[test]
fn concurrent_stores_merge_non_conflicting_changes_instead_of_overwriting() {
    let dir = tempfile::tempdir().unwrap();
    let state_path = dir.path().join("state.json");
    let store_a = StateStore::at(&state_path);
    let store_b = StateStore::at(&state_path);

    let mut initial = Saved::default();
    initial.view.folders.push(saved_folder(at("/shared/one")));
    assert!(store_a.write(store_a.ticket(), &initial).unwrap());

    let mut a_state = store_a.load().unwrap();
    let mut b_state = store_b.load().unwrap();

    b_state.view.folders.push(SavedFolder {
        path: at("/shared/from-b"),
        ..SavedFolder::default()
    });
    b_state.appearance = crate::Appearance::Dark;
    b_state.smart_views.push(super::SavedSmartView {
        id: "sv-b".into(),
        name: "From B".into(),
        query: "clouds".into(),
        ..super::SavedSmartView::default()
    });
    assert!(store_b.write(store_b.ticket(), &b_state).unwrap());

    a_state.view.folders.push(SavedFolder {
        path: at("/shared/from-a"),
        ..SavedFolder::default()
    });
    a_state.view.query = "edited-in-a".into();
    a_state.explorer_hidden = true;
    assert!(store_a.write(store_a.ticket(), &a_state).unwrap());

    let merged = store_b.load().unwrap();
    let roots: Vec<PathBuf> = merged.view.folders.iter().map(|f| f.path.clone()).collect();
    assert_eq!(
        roots,
        vec![
            at("/shared/one"),
            at("/shared/from-b"),
            at("/shared/from-a")
        ]
    );
    assert_eq!(merged.appearance, crate::Appearance::Dark);
    assert_eq!(merged.smart_views.len(), 1);
    assert_eq!(merged.smart_views[0].id, "sv-b");
    assert_eq!(merged.view.query, "edited-in-a");
    assert!(merged.explorer_hidden);

    let mut a_del = store_a.load().unwrap();
    let mut b_add = store_b.load().unwrap();
    b_add.view.folders.push(SavedFolder {
        path: at("/shared/from-b-2"),
        ..SavedFolder::default()
    });
    assert!(store_b.write(store_b.ticket(), &b_add).unwrap());
    a_del
        .view
        .folders
        .retain(|f| f.path != at("/shared/from-a"));
    assert!(store_a.write(store_a.ticket(), &a_del).unwrap());

    let after_del = store_b.load().unwrap();
    let after_roots: Vec<PathBuf> = after_del
        .view
        .folders
        .iter()
        .map(|f| f.path.clone())
        .collect();
    assert_eq!(
        after_roots,
        vec![
            at("/shared/one"),
            at("/shared/from-b"),
            at("/shared/from-b-2"),
        ]
    );
}

#[test]
fn a_state_that_cannot_be_used_is_kept_beside_the_one_that_replaces_it() {
    let wrong_type = br#"{"version": 3, "folders": 3}"#;
    for bytes in [&wrong_type[..], b"{\"version\": 4}", b"{", b"\xff\xfe"] {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::at(dir.path().join("state.json"));
        fs::write(store.path(), bytes).unwrap();
        assert_eq!(store.load(), None);
        assert_eq!(names_in(dir.path()), ["state.json"], "nothing saved yet");
        let mut saved = full(dir.path());
        assert!(store.write(store.ticket(), &saved).unwrap());
        assert_eq!(names_in(dir.path()), ["state.json", "state.json.bak"]);
        assert_eq!(fs::read(dir.path().join("state.json.bak")).unwrap(), bytes);
        assert_eq!(store.load(), Some(saved.clone()));
        // Later saves leave it alone.
        saved.view.query = "later".into();
        assert!(store.write(store.ticket(), &saved).unwrap());
        assert_eq!(fs::read(dir.path().join("state.json.bak")).unwrap(), bytes);
    }
}

#[test]
fn only_a_file_with_something_in_it_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let store = StateStore::at(dir.path().join("state.json"));
    let mut saved = full(dir.path());
    for (query, there) in [("missing", None), ("usable", None), ("empty", Some(""))] {
        if let Some(text) = there {
            fs::write(store.path(), text).unwrap();
        }
        let _saved = store.load();
        saved.view.query = query.into();
        assert!(store.write(store.ticket(), &saved).unwrap());
        assert_eq!(names_in(dir.path()), ["state.json"], "{query}");
    }
}

#[test]
fn a_state_that_cannot_be_kept_is_not_written_over() {
    let dir = tempfile::tempdir().unwrap();
    let store = StateStore::at(dir.path().join("state.json"));
    fs::write(store.path(), "{").unwrap();
    // A folder with something in it stands where the backup goes.
    fs::create_dir_all(dir.path().join("state.json.bak/inside")).unwrap();
    assert_eq!(store.load(), None);
    store.write(store.ticket(), &Saved::default()).unwrap_err();
    assert_eq!(fs::read(store.path()).unwrap(), b"{");
    assert_eq!(names_in(dir.path()), ["state.json", "state.json.bak"]);
}

#[test]
fn a_write_that_fails_leaves_no_temporary_file() {
    let dir = tempfile::tempdir().unwrap();
    // A folder where the state file should be: the rename over it fails
    // after the temporary file is written.
    fs::create_dir_all(dir.path().join("state.json/inside")).unwrap();
    let store = StateStore::at(dir.path().join("state.json"));
    assert_eq!(store.load(), None);
    store.write(store.ticket(), &Saved::default()).unwrap_err();
    assert_eq!(names_in(dir.path()), ["state.json"]);
    assert!(dir.path().join("state.json/inside").is_dir());
}

#[test]
fn the_state_lives_in_the_config_folder_named_for_the_app() {
    assert_eq!(split_app_id(), ("ai", "brainstrike", "viewer"));
    if std::env::var_os(super::STATE_FILE_VAR).is_none() {
        let store = StateStore::in_config_dir().unwrap();
        assert!(store.path().ends_with("state.json"));
        #[cfg(target_os = "macos")]
        assert!(
            store
                .path()
                .ends_with(format!("Library/Application Support/{APP_ID}/state.json")),
            "{}",
            store.path().display()
        );
    }
}

#[test]
fn shortcuts_history_and_the_instance_file_sit_beside_the_state_file() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("trial.json");
    let store = StateStore::at(&state);
    let own = store.own_files();
    for path in [&store.keymap, &store.command_history, &store.mcp_instance] {
        assert_eq!(path.parent(), state.parent());
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with("trial.json."), "{name}");
        assert!(own.contains(path));
        assert!(own.contains(&dir.path().join(format!(".{name}.lock"))));
    }
}

#[test]
fn a_file_that_cannot_be_updated_stays_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("keymap.json");
    fs::write(&path, "before").unwrap();
    super::update_file(&path, |_| Err(std::io::ErrorKind::Other.into())).unwrap_err();
    assert_eq!(fs::read(&path).unwrap(), b"before");

    let folder = dir.path().join("folder.json");
    fs::create_dir_all(folder.join("inside")).unwrap();
    super::update_file(&folder, |_| Ok(Vec::new())).unwrap_err();
    let names = names_in(dir.path());
    assert!(!names.iter().any(|name| name.contains(".tmp")), "{names:?}");
}

#[test]
fn the_bundle_names_the_same_identifier() {
    let plist = include_str!("../../bundle/Info.plist");
    assert!(plist.contains(&format!("<string>{APP_ID}</string>")));
    // STR-51: accept mounted volumes and network shares via Dock and Open With.
    assert!(plist.contains("<string>public.folder</string>"));
    assert!(plist.contains("<string>public.volume</string>"));
}

/// The folders a plan opens.
fn opened(launch: &Launch) -> Vec<PathBuf> {
    match launch {
        Launch::Folders(folders) => folders.clone(),
        Launch::Empty => Vec::new(),
        Launch::Tree(_) => panic!("a plan never opens a tree from memory"),
    }
}

/// The folders a plan's view restores.
fn restored(view: Option<&SavedView>) -> Vec<PathBuf> {
    view.map_or_else(Vec::new, |view| {
        view.folders
            .iter()
            .map(|folder| folder.path.clone())
            .collect()
    })
}

#[test]
fn folder_arguments_open_exactly_those_each_with_its_own_saved_view() {
    let dir = tempfile::tempdir().unwrap();
    let root = explorer::canonical(dir.path()).unwrap();
    for folder in ["a", "b", "c"] {
        fs::create_dir_all(root.join(folder)).unwrap();
    }
    let (a, b, c) = (root.join("a"), root.join("b"), root.join("c"));
    let mut saved = full(&a);
    saved.view.folders[1].path.clone_from(&b);

    // A saved folder by another spelling of its path, and one not saved.
    let plan = plan_launch(vec![root.join("c/../a"), c.clone()], Some(saved.clone()));
    assert_eq!(opened(&plan.launch), [root.join("c/../a"), c.clone()]);
    assert_eq!(restored(plan.view.as_ref()), std::slice::from_ref(&a));
    let view = plan.view.unwrap();
    assert_eq!(view.query, saved.view.query);
    assert_eq!(plan.explorer_width, Some(412.5));
    assert!(plan.explorer_hidden);
    assert!(plan.window.is_some());
    assert!(!plan.check_updates);
    assert_eq!(plan.last_update_check, Some(1_764_158_400));

    // Folders never saved: no view, but the window and the width stay.
    let plan = plan_launch(vec![c.clone()], Some(saved.clone()));
    assert_eq!(opened(&plan.launch), [c]);
    assert_eq!(plan.view, None);
    assert_eq!(plan.window, saved.window);

    // A folder that does not exist opens, to show its error.
    let plan = plan_launch(vec![root.join("gone")], Some(saved));
    assert_eq!(opened(&plan.launch), [root.join("gone")]);
    assert_eq!(plan.view, None);
}

#[test]
fn a_file_argument_reopens_the_saved_folders_and_opens_the_file() {
    let saved_dir = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let file = elsewhere.path().join("photo.png");
    fs::write(&file, b"png").unwrap();
    let folder = explorer::canonical(saved_dir.path()).unwrap();
    let saved = Saved {
        view: SavedView {
            folders: vec![SavedFolder {
                path: folder.clone(),
                ..SavedFolder::default()
            }],
            ..SavedView::default()
        },
        ..Saved::default()
    };

    let plan = plan_launch(vec![file.clone()], Some(saved));
    assert_eq!(opened(&plan.launch), [folder.clone(), file]);
    // The saved folder keeps its saved view.
    assert_eq!(restored(plan.view.as_ref()), [folder]);
}

#[test]
fn files_after_folder_arguments_open_after_them_without_changing_which_folders() {
    let dir = tempfile::tempdir().unwrap();
    let root = explorer::canonical(dir.path()).unwrap();
    fs::create_dir_all(root.join("a")).unwrap();
    fs::create_dir_all(root.join("b")).unwrap();
    fs::write(root.join("a/one.txt"), "1").unwrap();
    let mut saved = full(&root.join("a"));
    saved.view.folders[1].path = root.join("b");

    // The file is named first, yet opens after the folder.
    let file = root.join("a/one.txt");
    let plan = plan_launch(vec![file.clone(), root.join("b")], Some(saved));
    assert_eq!(opened(&plan.launch), [root.join("b"), file]);
    assert_eq!(restored(plan.view.as_ref()), [root.join("b")]);
}

#[test]
fn a_path_resolves_as_far_as_it_exists() {
    let dir = tempfile::tempdir().unwrap();
    let real = explorer::canonical(dir.path()).unwrap();
    // The temporary folder's own path may go through a link (/var on macOS).
    assert_eq!(resolve(dir.path()), real);
    assert_eq!(
        resolve(&dir.path().join("gone/deeper")),
        real.join("gone/deeper")
    );
    assert!(resolve(Path::new("relative-and-missing")).is_absolute());
}

#[test]
fn a_folder_argument_that_is_missing_keeps_its_saved_view() {
    let dir = tempfile::tempdir().unwrap();
    let away = explorer::canonical(dir.path()).unwrap().join("away");
    let saved = full(&away);
    let plan = plan_launch(vec![dir.path().join("away")], Some(saved));
    assert_eq!(restored(plan.view.as_ref()), std::slice::from_ref(&away));
}

#[test]
fn no_argument_reopens_the_saved_folders_that_still_exist() {
    let dir = tempfile::tempdir().unwrap();
    let root = explorer::canonical(dir.path()).unwrap();
    fs::create_dir_all(root.join("second")).unwrap();
    let saved = full(&root);

    let plan = plan_launch(Vec::new(), Some(saved.clone()));
    assert_eq!(opened(&plan.launch), [root.clone(), root.join("second")]);
    assert_eq!(plan.view, Some(saved.view.clone()));

    // One that no longer exists is dropped.
    fs::remove_dir(root.join("second")).unwrap();
    let plan = plan_launch(Vec::new(), Some(saved));
    assert_eq!(opened(&plan.launch), std::slice::from_ref(&root));
    assert_eq!(restored(plan.view.as_ref()), std::slice::from_ref(&root));

    let gone = full(&root.join("gone"));
    let plan = plan_launch(Vec::new(), Some(gone));
    assert!(matches!(plan.launch, Launch::Empty));
    assert_eq!(plan.view, None);
    assert_eq!(plan.explorer_width, Some(412.5));

    let plan = plan_launch(Vec::new(), None);
    assert!(matches!(plan.launch, Launch::Empty));
    assert!(plan.window.is_none() && plan.explorer_width.is_none());
    assert!(!plan.explorer_hidden);
    assert!(plan.check_updates);
    assert_eq!(plan.last_update_check, None);
}

#[test]
fn a_window_is_moved_and_shrunk_onto_the_display() {
    let display = Bounds::new(point(px(0.), px(25.)), size(px(1440.), px(875.)));
    let inside = Bounds::new(point(px(100.), px(100.)), size(px(800.), px(600.)));
    assert_eq!(fit(inside, display), inside);
    // Off the right and bottom edges, as after unplugging a larger display.
    let off = Bounds::new(point(px(2500.), px(1400.)), size(px(800.), px(600.)));
    assert_eq!(
        fit(off, display),
        Bounds::new(point(px(640.), px(300.)), size(px(800.), px(600.)))
    );
    // Above and left of it, and larger than it.
    let huge = Bounds::new(point(px(-50.), px(-10.)), size(px(3000.), px(2000.)));
    assert_eq!(fit(huge, display), display);
}

#[test]
fn a_snapshot_names_each_folder_in_order() {
    let tree = Arc::new(Tree::from_paths(&["docs/a.md", "docs/b.md", "src/main.rs"]).unwrap());
    let mut explorer = Explorer::new(Arc::clone(&tree));
    explorer.toggle_check(tree.find("docs").unwrap());
    explorer.toggle_folder(tree.find("src").unwrap());
    // A folder still waiting for its scan keeps the view it waits with.
    let waiting = saved_folder(PathBuf::from("/nowhere"));
    let view = SnapshotView {
        live: Some(explorer.snapshot()),
        folders: vec![
            FolderSnapshot::Waiting(waiting.clone()),
            FolderSnapshot::Live(PathBuf::new()),
            FolderSnapshot::Live(PathBuf::from("/not/on/screen")),
        ],
        rest: SavedView {
            current: Some("/x/docs/a.md".into()),
            ..SavedView::default()
        },
    };
    let saved = Snapshot {
        view,
        explorer_width: Some(300.),
        explorer_hidden: true,
        window: None,
        indexing_paused: false,
        model_profile: None,
        compute_mode: crate::ComputeMode::Auto,
        indexing_resources: crate::IndexingResources::Balanced,
        media_indexing: crate::MediaIndexing::Enabled,
        vision_detail: crate::VisionDetail::Balanced,
        check_updates: false,
        last_update_check: Some(7),
        appearance: crate::Appearance::Light,
        smart_views: Vec::new(),
        concepts: Vec::new(),
        folder_index_policies: std::collections::BTreeMap::new(),
        welcome_tips: crate::WelcomeTips::Hidden,
        mcp_mode: crate::McpAccessMode::Off,
    }
    .saved();
    assert_eq!(
        saved.view.folders,
        [
            waiting,
            SavedFolder {
                path: PathBuf::new(),
                open: vec!["src".into()],
                selection: SavedSelection {
                    folders: vec!["docs".into()],
                    files: vec![],
                },
            },
            SavedFolder {
                path: "/not/on/screen".into(),
                ..SavedFolder::default()
            },
        ]
    );
    assert_eq!(saved.view.current, Some(PathBuf::from("/x/docs/a.md")));
    assert_eq!(saved.explorer_width, Some(300.));
    assert!(saved.explorer_hidden);
    assert!(!saved.check_updates);
    assert_eq!(saved.last_update_check, Some(7));
    assert_eq!(saved.welcome_tips, crate::WelcomeTips::Hidden);
}

/// Saving 100,000 checked files. Run in release:
/// `cargo test --release -p viewer --lib -- --ignored --nocapture timing_saving`.
#[test]
#[ignore = "timing probe; run in release with --ignored --nocapture"]
#[expect(clippy::print_stderr, reason = "the probe reports its timings")]
fn timing_saving_a_hundred_thousand_checked_files() {
    use std::time::Instant;

    // 100 folders of 10 folders of 100 files: 100,000 files with
    // realistic relative paths.
    let file_names: Vec<String> = (0..100)
        .flat_map(|a| {
            (0..10).flat_map(move |b| {
                (0..100).map(move |c| format!("module-{a:03}/part-{b:02}/file-{c:03}.rs"))
            })
        })
        .collect();
    let paths: Vec<&str> = file_names.iter().map(String::as_str).collect();
    let tree = Arc::new(Tree::from_paths(&paths).unwrap());
    let dir = tempfile::tempdir().unwrap();
    let store = StateStore::at(dir.path().join("state.json"));

    for (case, skip_every) in [
        ("all checked", None),
        ("every file but one per folder", Some(100)),
    ] {
        let mut explorer = Explorer::new(Arc::clone(&tree));
        explorer.select_all();
        if let Some(every) = skip_every {
            for id in tree.ids().filter(|&id| tree.is_file(id)).step_by(every) {
                explorer.toggle_check(id);
            }
        }
        let checked = explorer.selection().count();
        let started = Instant::now();
        let snapshot = Snapshot {
            view: SnapshotView {
                live: Some(explorer.snapshot()),
                folders: vec![FolderSnapshot::Live(PathBuf::new())],
                rest: SavedView::default(),
            },
            explorer_width: Some(300.),
            explorer_hidden: false,
            window: None,
            indexing_paused: false,
            model_profile: None,
            compute_mode: crate::ComputeMode::Auto,
            indexing_resources: crate::IndexingResources::Balanced,
            media_indexing: crate::MediaIndexing::Enabled,
            vision_detail: crate::VisionDetail::Balanced,
            check_updates: true,
            last_update_check: None,
            appearance: crate::Appearance::System,
            smart_views: Vec::new(),
            concepts: Vec::new(),
            folder_index_policies: std::collections::BTreeMap::new(),
            welcome_tips: crate::WelcomeTips::Show,
            mcp_mode: crate::McpAccessMode::Off,
        };
        let ui = started.elapsed();
        let saved = snapshot.saved();
        let named = started.elapsed();
        let bytes = encode(&saved).unwrap();
        let encoded = started.elapsed();
        assert!(store.write(store.ticket(), &saved).unwrap());
        let written = started.elapsed();
        let loaded = Instant::now();
        let back = store.load().unwrap();
        let read = loaded.elapsed();
        let mut restored = Explorer::new(Arc::clone(&tree));
        let folder = &saved.view.folders[0];
        assert!(restored.restore_folder(folder));
        assert_eq!(restored.selection(), explorer.selection());
        assert_eq!(back.view.folders.len(), 0, "a tree in memory is not saved");
        eprintln!(
            "{case}: {checked} checked, {} folder and {} file entries, {} bytes; \
             UI thread {ui:.2?}, named {named:.2?}, encoded {encoded:.2?}, written {written:.2?}; \
             read back {read:.2?}",
            folder.selection.folders.len(),
            folder.selection.files.len(),
            bytes.len(),
        );
    }
}

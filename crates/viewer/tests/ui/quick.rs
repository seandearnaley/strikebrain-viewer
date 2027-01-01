use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext, point, px};
use viewer::{
    AppState, AppView, AudioOutput, OpenFullCallback, QuickView, StateStore, open_main_window,
    open_quick_window,
};

use crate::{Locked, clipboard, dispatch, finish_open, folder, node_at, press, read, write};

fn open_quick(
    cx: &mut TestAppContext,
    path: PathBuf,
    store: Option<StateStore>,
    on_open_full: Option<OpenFullCallback>,
) -> (AnyWindowHandle, Entity<QuickView>) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        viewer::init(cx);
    });
    let opening = cx
        .update(|cx| open_quick_window(path, store, AudioOutput::Silent, false, on_open_full, cx));
    let opened = finish_open(cx, opening).expect("open quick window");
    cx.run_until_parked();
    opened
}

#[gpui_kit::test]
fn a_window_on_its_way_to_the_full_one_never_quits_the_app(cx: &mut TestAppContext) {
    let dir = folder(&[("poem.txt", "Body text.")]);
    cx.update(|cx| {
        gpui_kit::init(cx);
        viewer::init(cx);
    });
    let asked = Rc::new(RefCell::new(0));
    let count = Rc::clone(&asked);
    let to_full = OpenFullCallback::new(move |_, _, _| *count.borrow_mut() += 1);
    let path = dir.path().join("poem.txt");
    let opening =
        cx.update(|cx| open_quick_window(path, None, AudioOutput::Silent, true, Some(to_full), cx));
    let (handle, _) = finish_open(cx, opening).expect("open quick window");
    cx.run_until_parked();
    let closes_alone = |cx: &mut TestAppContext| {
        gpui_kit::VisualTestContext::from_window(handle, cx).simulate_close()
    };
    assert!(!closes_alone(cx), "the last window quits the app");
    press(cx, handle, "enter");
    assert_eq!(*asked.borrow(), 1);
    assert!(closes_alone(cx), "the full window is still opening");
}

#[gpui_kit::test]
fn a_closed_quick_window_leaves_no_player_behind(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let kick = dir.path().join("kick.wav");
    crate::audio::write_sample_wav(&kick, 48_000, 800, 62.0, None, None);
    let (handle, quick) = open_quick(cx, kick, None, None);
    let playing = cx.update(|cx| quick.read(cx).stage_probe(cx).audio_playing());
    assert!(playing);
    let state = cx.update(|cx| quick.read(cx).state().downgrade());
    drop(quick);
    press(cx, handle, "escape");
    cx.run_until_parked();
    assert!(cx.update(|cx| cx.windows().is_empty()));
    assert!(state.upgrade().is_none());
}

#[gpui_kit::test]
fn single_image_opens_bare_window_sized_to_fit_without_workspace_chrome(cx: &mut TestAppContext) {
    let dir = folder(&[("sibling.txt", "ignored sibling")]);
    let img_path = dir.path().join("wide.png");
    image::RgbaImage::from_pixel(640, 320, image::Rgba([20, 40, 80, 255]))
        .save(&img_path)
        .unwrap();

    let state_dir = tempfile::tempdir().unwrap();
    let state_path = state_dir.path().join("state.json");
    let store = StateStore::at(&state_path);

    let (handle, quick) = open_quick(cx, img_path, Some(store), None);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let bounds = window.viewport_size();
        assert!(
            bounds.width > bounds.height,
            "landscape image should open wider than tall: {bounds:?}"
        );
        assert_eq!(window.find("quick-title").label(), Some("wide.png"));
        assert_eq!(
            window.find("quick-open-full").label(),
            Some("Open in Full Window")
        );
        assert!(window.try_find("stage-image").is_some());
        for absent in [
            "tree",
            "filter",
            "back",
            "forward",
            "title-search",
            "present",
            "inspector-toggle",
            "related-toggle",
            "stage-find-similar",
            "stage-crop-search",
        ] {
            assert!(
                window.try_find(absent).is_none(),
                "quick window should hide workspace control `{absent}`"
            );
        }
    })
    .unwrap();

    let state = cx.update(|cx| quick.read(cx).state().clone());
    let nodes = cx.update(|cx| state.read(cx).explorer().unwrap().tree().node_count());
    assert_eq!(
        nodes, 2,
        "tree must hold only virtual root and the one file"
    );
    assert!(
        !state_path.exists(),
        "quick window must not create or mutate saved workspace state"
    );
}

#[gpui_kit::test]
fn space_and_escape_close_quick_window_while_find_takes_escape_and_space(cx: &mut TestAppContext) {
    let dir = folder(&[("note.txt", "alpha beta\ngamma delta\n")]);
    let file = dir.path().join("note.txt");

    let (handle, _) = open_quick(cx, file.clone(), None, None);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("stage-code").is_some());
        window.press("secondary-f", cx);
        window.render_frame(cx);
        assert!(window.try_find("stage-find-bar").is_some());
        window.input("alpha beta", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(
        cx.update(|cx| cx.windows().len()),
        1,
        "typing space inside Find must not close the quick window"
    );

    press(cx, handle, "escape");
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find("stage-find-bar").is_none(),
            "first Escape dismisses Find"
        );
    })
    .unwrap();
    assert_eq!(cx.update(|cx| cx.windows().len()), 1);

    press(cx, handle, "escape");
    assert!(
        cx.update(|cx| cx.windows().is_empty()),
        "second Escape closes the quick window"
    );

    let (handle, _) = open_quick(cx, file, None, None);
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    press(cx, handle, "space");
    assert!(
        cx.update(|cx| cx.windows().is_empty()),
        "Space closes the quick window"
    );
}

type OpenedMain = Rc<RefCell<Option<(AnyWindowHandle, Entity<AppView>)>>>;

#[gpui_kit::test]
fn enter_and_title_button_open_the_same_file_in_the_full_window(cx: &mut TestAppContext) {
    let dir = folder(&[("poem.md", "# Title\n\nBody text.\n")]);
    let file = dir.path().join("poem.md");
    let opened: OpenedMain = Rc::new(RefCell::new(None));

    let slot = Rc::clone(&opened);
    let callback = OpenFullCallback::new(move |path, quick_handle, cx| {
        let slot = Rc::clone(&slot);
        let task = open_main_window(vec![path], None, false, false, cx);
        cx.spawn(async move |cx| {
            let main = task.await.expect("open full workspace window");
            *slot.borrow_mut() = Some(main);
            let _closed = quick_handle.update(cx, |_, window, _| window.remove_window());
        })
        .detach();
    });

    let (quick_handle, _) = open_quick(cx, file.clone(), None, Some(callback.clone()));
    cx.update_window(quick_handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    press(cx, quick_handle, "enter");

    let (main_handle, main_view) = opened
        .borrow_mut()
        .take()
        .expect("Enter opens the full workspace window");
    let windows = cx.update(|cx| cx.windows());
    assert_eq!(windows, vec![main_handle]);
    let expected = node_at(cx, &main_view, &file);
    assert_eq!(read(cx, &main_view, AppState::current), Some(expected));
    cx.update_window(main_handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("tree").is_some());
        window.remove_window();
    })
    .unwrap();
    cx.run_until_parked();

    let (quick_handle, _) = open_quick(cx, file.clone(), None, Some(callback));
    cx.update_window(quick_handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("quick-open-full", cx);
    })
    .unwrap();
    cx.run_until_parked();
    let (main_handle, main_view) = opened
        .borrow_mut()
        .take()
        .expect("Open in Full Window button promotes to the full workspace");
    assert_eq!(cx.update(|cx| cx.windows()), vec![main_handle]);
    let expected = node_at(cx, &main_view, &file);
    assert_eq!(read(cx, &main_view, AppState::current), Some(expected));
}

#[gpui_kit::test]
fn quick_window_never_lists_its_parent_folder(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "only.rs", "fn answer() -> u32 { 42 }\n");
    write(dir.path(), "secret.txt", "never read");
    let Some(_lock) = Locked::unlisted(dir.path()) else {
        return;
    };
    let (handle, quick) = open_quick(cx, dir.path().join("only.rs"), None, None);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("stage-code").is_some());
    })
    .unwrap();
    let probe = cx.update(|cx| quick.read(cx).stage_probe(cx));
    assert!(probe.loads() >= 1);
}

#[gpui_kit::test]
fn csv_quick_window_toggles_table_and_closes_without_affecting_open_workspace(
    cx: &mut TestAppContext,
) {
    let dir = folder(&[("scores.csv", "name,score\nalice,10\nbob,20\n")]);
    let (main_handle, _) =
        crate::open_app(cx, viewer::Launch::Folders(vec![dir.path().to_owned()]));
    let opening = cx.update(|cx| {
        open_quick_window(
            dir.path().join("scores.csv"),
            None,
            AudioOutput::Silent,
            true,
            None,
            cx,
        )
    });
    let (quick_handle, _) = finish_open(cx, opening).expect("open quick csv");
    cx.run_until_parked();
    assert_eq!(cx.update(|cx| cx.windows().len()), 2);

    cx.update_window(quick_handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("stage-table").is_some());
    })
    .unwrap();

    press(cx, quick_handle, "t");
    cx.update_window(quick_handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("stage-code").is_some());
    })
    .unwrap();

    press(cx, quick_handle, "space");
    assert_eq!(
        cx.update(|cx| cx.windows()),
        vec![main_handle],
        "closing a quick window leaves the open workspace window intact"
    );
}

fn open_main(cx: &mut TestAppContext, store: StateStore) -> AnyWindowHandle {
    cx.update(|cx| {
        gpui_kit::init(cx);
        viewer::init(cx);
    });
    let opening = cx.update(|cx| open_main_window(Vec::new(), Some(store), false, false, cx));
    let (handle, _) = finish_open(cx, opening).expect("open the main window");
    cx.run_until_parked();
    handle
}

fn choose_and_wait_for_the_save(cx: &mut TestAppContext, handle: AnyWindowHandle, action: &str) {
    cx.update_window(handle, |_, window, cx| {
        let action = cx.build_action(action, None).expect("a known action");
        window.dispatch_action(action, cx);
    })
    .expect("the window is open");
    cx.run_until_parked();
    cx.executor().advance_clock(viewer::SAVE_DELAY);
    cx.run_until_parked();
}

fn ticked_and_dark(cx: &mut TestAppContext) -> (Vec<String>, bool) {
    let ticked = crate::menus::appearance_checks(cx)
        .into_iter()
        .filter_map(|(name, checked)| checked.then_some(name))
        .collect();
    (ticked, cx.update(|cx| cx.theme().is_dark()))
}

#[gpui_kit::test]
fn opening_a_quick_window_does_not_undo_what_another_copy_saved(cx: &mut TestAppContext) {
    let dir = folder(&[("note.txt", "a note")]);
    let state_dir = tempfile::tempdir().unwrap();
    let state_path = state_dir.path().join("state.json");
    let ours = StateStore::at(&state_path);
    let main = open_main(cx, ours.clone());
    let other_copy = open_main(cx, StateStore::at(&state_path));
    let save_after = |cx: &mut TestAppContext, handle, action: &str| {
        choose_and_wait_for_the_save(cx, handle, action);
        StateStore::at(&state_path).load().expect("a state file")
    };

    assert!(save_after(cx, other_copy, "viewer::ToggleSidebar").explorer_hidden);
    open_quick(cx, dir.path().join("note.txt"), Some(ours), None);
    let saved = save_after(cx, main, "viewer::AppearanceDark");
    assert_eq!(saved.appearance, viewer::Appearance::Dark);
    assert!(saved.explorer_hidden);
}

#[gpui_kit::test]
fn an_appearance_chosen_in_either_kind_of_window_is_the_whole_apps(cx: &mut TestAppContext) {
    let dir = folder(&[("note.txt", "a note")]);
    let state_dir = tempfile::tempdir().unwrap();
    let state_path = state_dir.path().join("state.json");
    let store = StateStore::at(&state_path);
    let main = open_main(cx, store.clone());
    let (quick, _) = open_quick(cx, dir.path().join("note.txt"), Some(store), None);

    for (window, action, name, dark) in [
        (quick, "viewer::AppearanceDark", "Dark", true),
        (main, "viewer::AppearanceLight", "Light", false),
        (quick, "viewer::AppearanceDark", "Dark", true),
    ] {
        choose_and_wait_for_the_save(cx, window, action);
        assert_eq!(ticked_and_dark(cx), (vec![name.to_owned()], dark));
        let saved = StateStore::at(&state_path).load().expect("a state file");
        assert_eq!(format!("{:?}", saved.appearance), name);
    }
}

#[gpui_kit::test]
fn a_quick_window_alone_follows_the_saved_appearance_and_saves_no_choice(cx: &mut TestAppContext) {
    let dir = folder(&[("note.txt", "a note")]);
    let state_dir = tempfile::tempdir().unwrap();
    let state_path = state_dir.path().join("state.json");
    let saved = r#"{"version": 3, "appearance": "dark"}"#;
    std::fs::write(&state_path, saved).unwrap();
    let store = StateStore::at(&state_path);
    let (quick, _) = open_quick(cx, dir.path().join("note.txt"), Some(store.clone()), None);
    assert_eq!(ticked_and_dark(cx), (vec!["Dark".to_owned()], true));

    choose_and_wait_for_the_save(cx, quick, "viewer::AppearanceLight");
    assert_eq!(ticked_and_dark(cx), (vec!["Light".to_owned()], false));
    assert_eq!(std::fs::read_to_string(&state_path).unwrap(), saved);

    open_main(cx, store);
    assert_eq!(ticked_and_dark(cx), (vec!["Dark".to_owned()], true));
}

fn click_markdown_link(cx: &mut TestAppContext, handle: AnyWindowHandle) {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let bounds = window.find("stage-markdown").bounds();
        crate::click_without_frame(
            window,
            point(bounds.left() + px(120.), bounds.top() + px(36.)),
            cx,
        );
    })
    .expect("click Markdown link");
    cx.run_until_parked();
}

#[gpui_kit::test]
fn following_local_markdown_links_updates_quick_window_identity_and_promotes_folders(
    cx: &mut TestAppContext,
) {
    let dir = folder(&[
        ("first.md", "[second document link](second.md)\n"),
        ("second.md", "# Second\n\nBody.\n"),
        ("to_folder.md", "[open docs folder link](docs)\n"),
        ("docs/readme.txt", "hello"),
    ]);
    let first = dir.path().join("first.md");
    let second = explorer::canonical(&dir.path().join("second.md")).unwrap();
    let docs = explorer::canonical(&dir.path().join("docs")).unwrap();

    let promoted: Rc<RefCell<Vec<PathBuf>>> = Rc::new(RefCell::new(Vec::new()));
    let seen = Rc::clone(&promoted);
    let callback = OpenFullCallback::new(move |path, quick_handle, cx| {
        seen.borrow_mut().push(path);
        let _closed = quick_handle.update(cx, |_, window, _| window.remove_window());
    });

    let (handle, quick) = open_quick(cx, first, None, Some(callback.clone()));
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.find("quick-title").label(), Some("first.md"));
    })
    .unwrap();
    click_markdown_link(cx, handle);

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.find("quick-title").label(), Some("second.md"));
    })
    .unwrap();
    assert_eq!(cx.update(|cx| quick.read(cx).path().to_path_buf()), second);

    dispatch(cx, handle, viewer::keys::CopyPath);
    assert_eq!(clipboard(cx), Some(second.to_string_lossy().into_owned()));

    press(cx, handle, "enter");
    assert_eq!(*promoted.borrow(), vec![second]);
    assert!(cx.update(|cx| cx.windows().is_empty()));

    let (handle, _) = open_quick(cx, dir.path().join("to_folder.md"), None, Some(callback));
    click_markdown_link(cx, handle);
    assert_eq!(promoted.borrow().last(), Some(&docs));
    assert!(cx.update(|cx| cx.windows().is_empty()));
}

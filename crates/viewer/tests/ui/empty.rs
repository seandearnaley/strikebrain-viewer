use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, TestAppContext, px, size};
use viewer::{
    AppState, EXPLORER_MIN_WIDTH, Launch, SAVE_DELAY, Session, StateStore, WelcomeTips,
    open_main_window,
};

use crate::stage::{Shown, shown};
use crate::{
    click, drag_divider, finish_open, folder, name_of, node, open_app, open_app_with_session,
    press, read, row, rows_now,
};

#[gpui_kit::test]
fn first_launch_shows_welcome_stage_tips_and_add_folder_cta(cx: &mut TestAppContext) {
    let dir = folder(&[("notes.md", "# Hello")]);
    let (handle, view) = open_app(cx, Launch::Empty);

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("empty-folders").visible());
        assert!(window.find("stage-welcome").visible());
        assert_eq!(
            window.find("welcome-title").label(),
            Some("Strikebrain Viewer")
        );
        assert!(window.find("welcome-tips").visible());
        assert_eq!(window.find("welcome-hide-tips").label(), Some("Hide tips"));
        assert!(window.try_find("stage-empty").is_none());
        assert!(window.try_find("stage-idle").is_none());
        assert_eq!(window.find("stage-add-folder").label(), Some("Add Folder"));
        window.click("stage-add-folder", cx);
    })
    .unwrap();

    assert!(cx.did_prompt_for_paths());
    let path = dir.path().to_owned();
    cx.simulate_path_prompt_response(move |options| {
        assert!(options.directories && !options.files && options.multiple);
        Some(vec![path])
    });
    cx.run_until_parked();

    assert_eq!(
        rows_now(cx, handle),
        [name_of(dir.path()), "notes.md".into()]
    );
    assert_eq!(read(cx, &view, AppState::welcome_tips), WelcomeTips::Hidden);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("stage-welcome").is_none());
        assert!(window.try_find("stage-empty").is_none());
        assert!(window.find("stage-idle").visible());
    })
    .unwrap();
}

#[gpui_kit::test]
fn key_hints_follow_the_persons_shortcuts(cx: &mut TestAppContext) {
    let (modifier, plus) = if cfg!(target_os = "macos") {
        ("⌘", "")
    } else {
        ("Ctrl", "+")
    };
    let keys = |key: &str| Some(format!("{modifier}{plus}{key}"));
    let dir = folder(&[("notes.md", "# Hello")]);
    let shown = |cx: &mut TestAppContext, launch: Launch, keymap: &str, hint: &'static str| {
        let (handle, _view) = open_app(cx, launch);
        let path = dir.path().join("keymap.json");
        let file = format!(r#"{{"version": 1, "overrides": [{keymap}]}}"#);
        std::fs::write(&path, file).unwrap();
        cx.update(|cx| viewer::load_keymap_file(path, cx));
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            let found = window.try_find(hint)?;
            found.label().map(str::to_owned)
        })
        .unwrap()
    };
    let none = "";
    let search = r#"{"command": "search.open", "keys": "f9"}"#;
    let unbound = r#"{"command": "search.open", "keys": null},
        {"command": "workspace.add_folder", "keys": null}"#;
    let atlas = r#"{"command": "view.folder_atlas", "keys": "f8"}"#;
    let folders = || Launch::Folders(vec![dir.path().to_owned()]);
    for hint in ["title-search-key", "key-search"] {
        assert_eq!(shown(cx, folders(), none, hint), keys("K"), "{hint}");
        assert_eq!(shown(cx, folders(), search, hint).as_deref(), Some("F9"));
        assert_eq!(shown(cx, folders(), unbound, hint), None, "{hint}");
    }
    assert_eq!(shown(cx, Launch::Empty, none, "key-add-folder"), keys("O"));
    assert_eq!(shown(cx, Launch::Empty, unbound, "key-add-folder"), None);
    assert_eq!(shown(cx, Launch::Empty, none, "key-layouts"), keys("1–4"));
    assert_eq!(shown(cx, Launch::Empty, atlas, "key-layouts"), None);
}

#[gpui_kit::test]
fn hiding_and_showing_welcome_tips_persists_across_relaunches(cx: &mut TestAppContext) {
    let state_dir = tempfile::tempdir().unwrap();
    let store = StateStore::at(state_dir.path().join("state.json"));
    let (handle, view) = open_app_with_session(
        cx,
        Launch::Empty,
        Session {
            store: Some(store.clone()),
            ..Session::default()
        },
    );

    click(cx, handle, "welcome-hide-tips");
    assert_eq!(read(cx, &view, AppState::welcome_tips), WelcomeTips::Hidden);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("stage-welcome").is_none());
        assert!(window.try_find("welcome-tips").is_none());
        assert!(window.find("stage-empty").visible());
        assert_eq!(window.find("empty-title").label(), Some("No Folders Open"));
        assert_eq!(window.find("stage-add-folder").label(), Some("Add Folder"));
        assert_eq!(
            window.find("welcome-show-tips").label(),
            Some("Show quick tips")
        );
    })
    .unwrap();

    cx.executor().advance_clock(SAVE_DELAY);
    cx.run_until_parked();
    assert_eq!(store.load().unwrap().welcome_tips, WelcomeTips::Hidden);

    let mut second = cx.new_app();
    second.update(|cx| {
        gpui_kit::init(cx);
        viewer::init(cx);
    });
    let opening = second.update(|cx| {
        open_main_window(
            Vec::new(),
            Some(StateStore::at(store.path())),
            false,
            false,
            cx,
        )
    });
    let (second_handle, second_view) = finish_open(&second, opening).unwrap();
    second.run_until_parked();

    assert_eq!(
        read(&mut second, &second_view, AppState::welcome_tips),
        WelcomeTips::Hidden
    );
    second
        .update_window(second_handle, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("stage-welcome").is_none());
            assert!(window.find("stage-empty").visible());
        })
        .unwrap();

    click(&mut second, second_handle, "welcome-show-tips");
    assert_eq!(
        read(&mut second, &second_view, AppState::welcome_tips),
        WelcomeTips::Show
    );
    second
        .update_window(second_handle, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.find("stage-welcome").visible());
            assert!(window.find("welcome-tips").visible());
        })
        .unwrap();

    second.executor().advance_clock(SAVE_DELAY);
    second.run_until_parked();
    assert_eq!(store.load().unwrap().welcome_tips, WelcomeTips::Show);
}

#[gpui_kit::test]
fn opening_and_removing_last_folder_graduates_to_quiet_empty_stage(cx: &mut TestAppContext) {
    let dir = folder(&[("main.rs", "fn main() {}\n")]);
    let (handle, view) = open_app(cx, Launch::Empty);

    click(cx, handle, "stage-add-folder");
    let path = dir.path().to_owned();
    cx.simulate_path_prompt_response(move |_| Some(vec![path]));
    cx.run_until_parked();

    let file = node(cx, &view, "main.rs");
    click(cx, handle, row(file));
    assert_eq!(shown(cx, handle), Some(Shown::Code("main.rs".into())));
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("stage-idle").is_none());
    })
    .unwrap();

    press(cx, handle, "home");
    press(cx, handle, "secondary-backspace");
    assert!(read(cx, &view, AppState::is_empty));
    assert_eq!(read(cx, &view, AppState::welcome_tips), WelcomeTips::Hidden);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("stage-welcome").is_none());
        assert!(window.try_find("stage-idle").is_none());
        assert!(window.find("stage-empty").visible());
        assert!(window.find("stage-add-folder").visible());
        assert!(window.find("welcome-show-tips").visible());
    })
    .unwrap();
}

#[gpui_kit::test]
fn empty_stage_fits_narrow_and_short_windows_without_clipping(cx: &mut TestAppContext) {
    let (handle, _) = open_app(cx, Launch::Empty);
    cx.simulate_window_resize(handle, size(px(680.), px(560.)));
    cx.run_until_parked();
    drag_divider(cx, handle, EXPLORER_MIN_WIDTH);

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let stage = window.find("stage-pane").bounds();
        for id in ["stage-add-folder", "welcome-tips", "welcome-hide-tips"] {
            let control = window.find(id);
            assert!(control.visible(), "{id}");
            assert!(control.bounds().left() >= stage.left(), "{id}");
            assert!(control.bounds().right() <= stage.right(), "{id}");
            assert!(control.bounds().top() >= stage.top(), "{id}");
            assert!(
                control.bounds().bottom() <= stage.bottom(),
                "{id}: {:?} vs stage {:?}",
                control.bounds(),
                stage
            );
        }
    })
    .unwrap();

    cx.simulate_window_resize(handle, size(px(480.), px(320.)));
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let stage = window.find("stage-pane").bounds();
        assert!(window.try_find("welcome-tips").is_none());
        let add = window.find("stage-add-folder");
        assert!(add.visible());
        assert!(add.bounds().left() >= stage.left());
        assert!(add.bounds().right() <= stage.right());
        assert!(add.bounds().top() >= stage.top());
        assert!(add.bounds().bottom() <= stage.bottom());
    })
    .unwrap();

    cx.simulate_window_resize(handle, size(px(680.), px(560.)));
    cx.run_until_parked();
    click(cx, handle, "welcome-hide-tips");
    cx.simulate_window_resize(handle, size(px(480.), px(320.)));
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let stage = window.find("stage-pane").bounds();
        for id in ["stage-add-folder", "welcome-show-tips"] {
            let control = window.find(id);
            assert!(control.visible(), "{id}");
            assert!(control.bounds().left() >= stage.left(), "{id}");
            assert!(control.bounds().right() <= stage.right(), "{id}");
            assert!(control.bounds().top() >= stage.top(), "{id}");
            assert!(
                control.bounds().bottom() <= stage.bottom(),
                "{id}: {:?} vs stage {:?}",
                control.bounds(),
                stage
            );
        }
    })
    .unwrap();
}

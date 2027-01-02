//! Opening the main window as the app launches: the folders and files from
//! the command line or the saved folders, the saved view and window, the
//! updater with its saved settings, and what the system hands over later
//! ("Open With", a folder or a file dropped on the Dock icon) as `file://`
//! URLs. A file shows where a folder lists it, or as a row of its own.

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

use explorer::{ScanOptions, Tree};
use gpui_kit::component::TitleBar;
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Entity, Result, Task, WindowBounds,
    WindowOptions, px, size,
};

use crate::app::file_ops::leave::Exit;
use crate::app::{AppView, EXPLORER_MIN_WIDTH, STAGE_MIN_WIDTH, Session};
use crate::audio::AudioOutput;
use crate::persist::{APP_ID, ResolvedOpen, SavedWindow, StateStore, fit, resolve_open_path};
use crate::quick::{
    OpenFullCallback, QUICK_MIN_HEIGHT, QUICK_MIN_WIDTH, QuickView, quick_window_size,
};
use crate::theme::{self, Appearance};
use crate::update::{self, Owner, UpdateOptions, UpdateSettings};

/// The shortest the window can be made, in pixels: the bar, the filter and
/// a few rows.
const MIN_HEIGHT: f32 = 240.0;

/// The latest release, as GitHub's API gives it.
const GITHUB_FEED: &str =
    "https://api.github.com/repos/seandearnaley/strikebrain-viewer/releases/latest";

/// Points the update checks at another feed, such as one served on this
/// machine for the check by hand.
const FEED_VAR: &str = "STRIKEBRAIN_VIEWER_UPDATE_FEED";

#[must_use]
pub fn single_file_target(paths: &[PathBuf]) -> Option<PathBuf> {
    if paths.len() != 1 {
        return None;
    }
    match resolve_open_path(&paths[0]) {
        ResolvedOpen::Path(resolved) => std::fs::metadata(&resolved)
            .ok()?
            .is_file()
            .then_some(resolved),
        ResolvedOpen::BrokenAlias { .. } => None,
    }
}

pub fn open_quick_window(
    path: PathBuf,
    store: Option<StateStore>,
    audio_output: AudioOutput,
    quit_when_last: bool,
    on_open_full: Option<OpenFullCallback>,
    cx: &mut App,
) -> Task<Result<(AnyWindowHandle, Entity<QuickView>)>> {
    let primary = cx.primary_display();
    let display_id = primary.as_ref().map(|display| display.id());
    let display_size = primary.map_or(size(px(1440.), px(900.)), |display| {
        display.visible_bounds().size
    });
    cx.spawn(async move |cx| {
        let (canonical, tree, appearance, win_size) = cx
            .background_spawn(async move {
                let appearance = store
                    .as_ref()
                    .and_then(StateStore::peek)
                    .map_or(Appearance::System, |saved| saved.appearance);
                let cancel = AtomicBool::new(false);
                let tree = explorer::scan(&path, ScanOptions::default(), &cancel)
                    .unwrap_or_else(|_| Tree::unreadable(&path));
                let canonical = tree.root_path().to_path_buf();
                let win_size = quick_window_size(&canonical, display_size);
                (canonical, tree, appearance, win_size)
            })
            .await;
        let opening = cx.update(|cx| {
            let window_bounds = Some(WindowBounds::centered(display_id, win_size, cx));
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds,
                    display_id,
                    window_min_size: Some(size(px(QUICK_MIN_WIDTH), px(QUICK_MIN_HEIGHT))),
                    app_id: Some(APP_ID.to_owned()),
                    ..TitleBar::window_options()
                },
                cx,
                move |window, cx| {
                    if !cx.has_global::<Appearance>() {
                        theme::set_appearance(appearance, window, cx);
                    }
                    let view = cx.new(|cx| {
                        QuickView::new(
                            canonical,
                            &tree,
                            audio_output,
                            quit_when_last,
                            on_open_full,
                            window,
                            cx,
                        )
                    });
                    let quick = view.downgrade();
                    window.on_window_should_close(cx, move |window, cx| {
                        let quits = quick.read_with(cx, |quick, _| quick.quits_when_last());
                        if quits.unwrap_or(quit_when_last) {
                            let this = window.window_handle();
                            if !cx.windows().into_iter().any(|other| other != this) {
                                cx.quit();
                                return false;
                            }
                        }
                        true
                    });
                    view
                },
            )
        });
        opening.await
    })
}

/// Opens the main window. `folders` are the command line's paths, folders
/// or files: the folders open as they would without the files, and each
/// file shows where a folder lists it or as a row of its own. The saved state
/// comes from `store`, which then also receives the window's state as it
/// changes. With `watch` the folders are followed on disk, as the app does;
/// with `updates` the app checks GitHub's latest release, or the feed
/// `STRIKEBRAIN_VIEWER_UPDATE_FEED` names, and offers an update, as the app
/// does. Tests that need determinism, or must not reach the network, leave
/// them off. Closing the window quits, so the state is saved by the quit
/// with the window still there.
///
/// Like [`gpui_kit::open_window`], the window opens asynchronously and the
/// returned task resolves once it is open.
pub fn open_main_window(
    folders: Vec<PathBuf>,
    store: Option<StateStore>,
    watch: bool,
    updates: bool,
    cx: &mut App,
) -> Task<Result<(AnyWindowHandle, Entity<AppView>)>> {
    let saved_opt = store.as_ref().and_then(StateStore::load);
    let saved = saved_opt.clone().unwrap_or_default();
    let (window_bounds, display_id) = match saved.window.as_ref() {
        Some(saved_window) => {
            let (bounds, display) = placement(saved_window, cx);
            (Some(bounds), display)
        }
        None => (None, None),
    };
    let session = Session {
        search_dir: crate::search::store(store.as_ref()),
        thumbnail_cache_dir: store
            .as_ref()
            .map(|store| store.thumbnail_cache.clone())
            .or_else(crate::stage::gallery::disk_cache::default_dir),
        indexing_paused: saved.indexing_paused,
        model_profile: saved.model_profile,
        compute_mode: saved.compute_mode,
        indexing_resources: saved.indexing_resources,
        media_indexing: saved.media_indexing,
        vision_detail: saved.vision_detail,
        index_executor: None,
        view: None,
        folder_layout: saved.view.folder_layout,
        tile_size: saved.view.tile_size,
        tile_crop: saved.view.tile_crop,
        explorer_width: saved.explorer_width,
        explorer_hidden: saved.explorer_hidden,
        appearance: saved.appearance,
        smart_views: saved.smart_views,
        concepts: saved.concepts,
        folder_index_policies: saved.folder_index_policies,
        welcome_tips: saved.welcome_tips,
        mcp_mode: saved.mcp_mode,
        mcp_mode_once: crate::McpAccessMode::from_env(),
        mcp_instance_path: store
            .as_ref()
            .and_then(|store| crate::mcp::http::default_instance_path(Some(store))),
        store,
        watch,
        audio_output: AudioOutput::System,
        image_ocr: crate::ImageOcr::System,
        trash_backend: crate::TrashBackend::System,
        clipboard_backend: crate::ClipboardBackend::System,
        opened_at: window_bounds.map(|bounds| bounds.get_bounds()),
        // Kept with or without an updater, so a window without one saves
        // them as they were.
        update_settings: UpdateSettings {
            automatic: saved.check_updates,
            last_check: saved.last_update_check,
        },
        updates: updates.then(update_options),
    };
    gpui_kit::open_window(
        WindowOptions {
            window_bounds,
            display_id,
            // Room for both panes at their narrowest.
            window_min_size: Some(size(
                px(EXPLORER_MIN_WIDTH + STAGE_MIN_WIDTH),
                px(MIN_HEIGHT),
            )),
            // What Linux matches a window to its desktop entry by.
            app_id: Some(APP_ID.to_owned()),
            // The Kit's title bar draws the window's top row: the system's
            // is transparent with its title hidden, and the app moves the
            // window.
            ..TitleBar::window_options()
        },
        cx,
        |window, cx| {
            // Resolve CLI and saved paths off the UI thread so slow mounts never block
            // window creation, while initializing deferred state before sidebar visibility.
            let view =
                cx.new(|cx| AppView::with_deferred_launch(folders, saved_opt, session, window, cx));
            let app = view.downgrade();
            window.on_window_should_close(cx, move |window, cx| {
                if app
                    .update(cx, |app, cx| app.leave(Exit::Quit, window, cx))
                    .is_err()
                {
                    cx.quit();
                }
                false
            });
            view
        },
    )
}

/// The updater's options for this installation: the feed, the running
/// version, who owns the installation, and the cache folder.
fn update_options() -> UpdateOptions {
    UpdateOptions {
        feed: feed(std::env::var(FEED_VAR).ok()),
        running: semver::Version::parse(env!("CARGO_PKG_VERSION"))
            .expect("Cargo's package version is SemVer"),
        owner: std::env::current_exe().map_or(Owner::ReleasePage, |exe| Owner::detect(&exe)),
        updates_dir: update::updates_dir().ok(),
    }
}

/// The feed `variable` names, or GitHub's when it names none.
fn feed(variable: Option<String>) -> String {
    variable
        .filter(|feed| !feed.is_empty())
        .unwrap_or_else(|| GITHUB_FEED.to_owned())
}

/// Where to open a window saved as `saved`: its display if still there,
/// else the primary one, with the bounds moved and shrunk into what that
/// display shows.
fn placement(saved: &SavedWindow, cx: &App) -> (WindowBounds, Option<gpui_kit::DisplayId>) {
    let display = cx
        .displays()
        .into_iter()
        .find(|display| {
            saved.display.is_some()
                && display.uuid().ok().map(|uuid| uuid.to_string()) == saved.display
        })
        .or_else(|| cx.primary_display());
    let Some(display) = display else {
        return (saved.bounds, None);
    };
    let area = display.visible_bounds();
    let fitted = |bounds: Bounds<_>| fit(bounds, area);
    let bounds = match saved.bounds {
        WindowBounds::Windowed(bounds) => WindowBounds::Windowed(fitted(bounds)),
        WindowBounds::Maximized(bounds) => WindowBounds::Maximized(fitted(bounds)),
        WindowBounds::Fullscreen(bounds) => WindowBounds::Fullscreen(fitted(bounds)),
    };
    (bounds, Some(display.id()))
}

/// The folder or file a `file://` URL names, percent-decoded; `None` for any other
/// URL or a malformed one.
#[must_use]
pub fn path_from_url(url: &str) -> Option<PathBuf> {
    let path = url.strip_prefix("file://")?;
    // A host part, if any, ends at the first slash; only the local host is
    // ours.
    let path = path.strip_prefix("localhost").unwrap_or(path);
    if !path.starts_with('/') {
        return None;
    }
    let mut bytes = Vec::with_capacity(path.len());
    let mut rest = path.as_bytes();
    while let Some((&byte, tail)) = rest.split_first() {
        if byte == b'%' {
            let hex = tail.get(..2)?;
            let text = std::str::from_utf8(hex).ok()?;
            bytes.push(u8::from_str_radix(text, 16).ok()?);
            rest = &tail[2..];
        } else {
            bytes.push(byte);
            rest = tail;
        }
    }
    let path = String::from_utf8(bytes).ok()?;
    Some(PathBuf::from(path))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{GITHUB_FEED, feed, path_from_url, single_file_target};

    #[test]
    fn single_file_target_matches_only_one_existing_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("note.txt");
        let second = dir.path().join("other.txt");
        std::fs::write(&file, "hi").unwrap();
        std::fs::write(&second, "there").unwrap();

        let expected = explorer::canonical(&file).unwrap();
        assert_eq!(
            single_file_target(std::slice::from_ref(&file)),
            Some(expected)
        );
        assert_eq!(single_file_target(&[]), None);
        assert_eq!(single_file_target(&[dir.path().to_path_buf()]), None);
        assert_eq!(single_file_target(&[file, second]), None);
        assert_eq!(single_file_target(&[dir.path().join("missing.txt")]), None);
    }

    #[test]
    fn the_feed_is_githubs_unless_the_variable_names_another() {
        assert_eq!(feed(None), GITHUB_FEED);
        assert_eq!(feed(Some(String::new())), GITHUB_FEED);
        assert_eq!(
            feed(Some("http://127.0.0.1:8000/latest".to_owned())),
            "http://127.0.0.1:8000/latest"
        );
    }

    #[test]
    fn a_file_url_names_its_path() {
        assert_eq!(
            path_from_url("file:///Users/sean/My%20Folder/"),
            Some(PathBuf::from("/Users/sean/My Folder/"))
        );
        assert_eq!(
            path_from_url("file://localhost/tmp/caf%C3%A9"),
            Some(PathBuf::from("/tmp/café"))
        );
        assert_eq!(
            path_from_url("file:///plain"),
            Some(PathBuf::from("/plain"))
        );
        for bad in [
            "https://example.com/x",
            "file://server/share",
            "file:///bad%2",
            "file:///bad%zz",
            "file:///bad%FF",
        ] {
            assert_eq!(path_from_url(bad), None, "{bad}");
        }
    }
}

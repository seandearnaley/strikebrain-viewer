// A release build on Windows opens no console window beside its own.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::path::PathBuf;
use std::process::ExitCode;

use futures::StreamExt as _;
use futures::channel::mpsc;
use viewer::{
    AppAssets, CLI_SEARCH_SUBCOMMAND, DRAW_PDF_PAGES, StateStore, draw_pdf_pages, open_main_window,
    path_from_url, run_cli_search,
};

/// What `--help` prints.
const USAGE: &str = "\
Usage: strikebrain-viewer [FOLDER or FILE]...
       strikebrain-viewer search [OPTIONS] <QUERY>...

Opens the folders, or with none the folders open last time, and shows each
file: in an open folder that holds it, or on its own.

  search         Search already-indexed folders and emit JSON (read-only)
  -h, --help     Print this and exit
  -V, --version  Print the version and exit";

#[expect(clippy::print_stdout, reason = "--help and --version answer on stdout")]
fn main() -> ExitCode {
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == DRAW_PDF_PAGES)
    {
        return draw_pdf_pages();
    }
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == CLI_SEARCH_SUBCOMMAND)
    {
        let rest: Vec<std::ffi::OsString> = std::env::args_os().skip(2).collect();
        return run_cli_search(&rest);
    }
    let flag = |short: &str, long: &str| {
        std::env::args_os()
            .skip(1)
            .any(|arg| arg == short || arg == long)
    };
    if flag("-V", "--version") {
        println!("strikebrain-viewer {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    if flag("-h", "--help") {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    // `strikebrain-viewer <folder or file>...` opens those folders, or with
    // none the folders open last time, as they were seen, and shows each
    // file in an open folder that lists it or as a row of its own.
    let asked: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let store = StateStore::in_config_dir();

    // Folders and files the system hands over, at launch or while running:
    // "Open With", or a drop on the Dock icon. They arrive as `file://`
    // URLs, off any GPUI context, so they wait in a channel for the window,
    // each batch whole: files handed over together show as the gallery.
    let (handed_over, mut batches) = mpsc::unbounded::<Vec<PathBuf>>();
    let app = gpui_kit::application().with_assets(AppAssets);
    app.on_open_urls(move |urls| {
        let paths = urls.iter().filter_map(|url| path_from_url(url)).collect();
        // The app is quitting when nothing listens.
        handed_over.unbounded_send(paths).unwrap_or_default();
    });
    app.run(move |cx| {
        gpui_kit::init(cx);
        viewer::init(cx);
        // Closing the window quits, as ⌘Q does: `open_main_window` makes
        // its close button quit, keeping the window for the quit's save.
        let opening = open_main_window(asked, store, true, true, cx);
        cx.spawn(async move |cx| {
            let (_, view) = opening.await.expect("open the main window");
            let view = view.downgrade();
            // Come to the front when launched from a terminal too. An
            // occluded window does not draw.
            cx.update(|cx| cx.activate(true));
            while let Some(paths) = batches.next().await {
                // The window is gone only as the app quits.
                let opened = view.update(cx, |view, cx| view.open_paths(paths, cx));
                opened.unwrap_or_default();
            }
        })
        .detach();
    });
    ExitCode::SUCCESS
}

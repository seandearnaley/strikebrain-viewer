// A release build on Windows opens no console window beside its own.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::path::PathBuf;
use std::process::ExitCode;

use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui_kit::{AnyWindowHandle, AppContext as _, AsyncApp, WeakEntity};
use viewer::{
    AppAssets, AppView, AudioOutput, CLI_SEARCH_SUBCOMMAND, DRAW_PDF_PAGES, MCP_SUBCOMMAND,
    OpenFullCallback, StateStore, draw_pdf_pages, load_user_command_stores, open_main_window,
    open_quick_window, path_from_url, run_cli_mcp, run_cli_search, single_file_target,
};

enum LaunchCommand {
    SystemPaths(Vec<PathBuf>),
    OpenInFull {
        path: PathBuf,
        close_quick: AnyWindowHandle,
    },
}

type MainWindowSlot = Option<(AnyWindowHandle, WeakEntity<AppView>)>;

async fn ensure_workspace(
    paths: Vec<PathBuf>,
    main_window: &mut MainWindowSlot,
    store: Option<&StateStore>,
    cx: &mut AsyncApp,
) {
    if let Some((handle, weak)) = main_window.as_ref()
        && weak.upgrade().is_some()
    {
        let (handle, weak) = (*handle, weak.clone());
        let _updated = weak.update(cx, |view, cx| view.open_paths(paths, cx));
        let _focused = handle.update(cx, |_, window, cx| {
            window.activate_window();
            cx.activate(true);
        });
        return;
    }
    let opening = cx.update(|cx| open_main_window(paths, store.cloned(), true, true, cx));
    let (handle, view) = opening.await.expect("open the main window");
    *main_window = Some((handle, view.downgrade()));
    cx.update(|cx| cx.activate(true));
}

async fn handle_system_paths(
    paths: Vec<PathBuf>,
    main_window: &mut MainWindowSlot,
    store: Option<&StateStore>,
    commands_tx: &mpsc::UnboundedSender<LaunchCommand>,
    cx: &mut AsyncApp,
) {
    let quick_file = {
        let probe = paths.clone();
        cx.background_spawn(async move { single_file_target(&probe) })
            .await
    };
    if let Some(file) = quick_file {
        let tx = commands_tx.clone();
        let on_full = OpenFullCallback::new(move |path, close_quick, _| {
            tx.unbounded_send(LaunchCommand::OpenInFull { path, close_quick })
                .unwrap_or_default();
        });
        let opening = cx.update(|cx| {
            open_quick_window(
                file,
                store.cloned(),
                AudioOutput::System,
                true,
                Some(on_full),
                cx,
            )
        });
        if opening.await.is_ok() {
            cx.update(|cx| cx.activate(true));
        } else {
            ensure_workspace(paths, main_window, store, cx).await;
        }
    } else {
        ensure_workspace(paths, main_window, store, cx).await;
    }
}

#[cfg(target_os = "macos")]
async fn initial_open_urls(
    batches: &mut mpsc::UnboundedReceiver<LaunchCommand>,
    cx: &AsyncApp,
) -> Option<LaunchCommand> {
    if let Ok(cmd) = batches.try_recv() {
        return Some(cmd);
    }
    let timer = std::pin::pin!(
        cx.background_executor()
            .timer(std::time::Duration::from_millis(35))
    );
    let next = std::pin::pin!(batches.next());
    match futures::future::select(next, timer).await {
        futures::future::Either::Left((cmd, _)) => cmd,
        futures::future::Either::Right(_) => None,
    }
}

/// What `--help` prints.
const USAGE: &str = "\
Usage: strikebrain-viewer [FOLDER or FILE]...
       strikebrain-viewer search [OPTIONS] <QUERY>...
       strikebrain-viewer mcp [OPTIONS]

Opens the folders, or with none the folders open last time, and shows each
file: in an open folder that holds it, or on its own. One file alone opens
in a compact window.

  search         Search already-indexed folders and emit JSON (read-only)
  mcp            Run the local MCP server over stdio (live GUI proxy or offline read-only)
  -h, --help     Print this and exit
  -V, --version  Print the version and exit";

#[expect(clippy::print_stdout, reason = "--help and --version answer on stdout")]
fn handle_cli_flags() -> Option<ExitCode> {
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == DRAW_PDF_PAGES)
    {
        return Some(draw_pdf_pages());
    }
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == CLI_SEARCH_SUBCOMMAND)
    {
        let rest: Vec<std::ffi::OsString> = std::env::args_os().skip(2).collect();
        return Some(run_cli_search(&rest));
    }
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == MCP_SUBCOMMAND)
    {
        let rest: Vec<std::ffi::OsString> = std::env::args_os().skip(2).collect();
        return Some(run_cli_mcp(&rest));
    }
    let flag = |short: &str, long: &str| {
        std::env::args_os()
            .skip(1)
            .any(|arg| arg == short || arg == long)
    };
    if flag("-V", "--version") {
        println!("strikebrain-viewer {}", env!("CARGO_PKG_VERSION"));
        return Some(ExitCode::SUCCESS);
    }
    if flag("-h", "--help") {
        println!("{USAGE}");
        return Some(ExitCode::SUCCESS);
    }
    None
}

fn main() -> ExitCode {
    if let Some(code) = handle_cli_flags() {
        return code;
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
    let (handed_over, mut batches) = mpsc::unbounded::<LaunchCommand>();
    let url_tx = handed_over.clone();
    let app = gpui_kit::application().with_assets(AppAssets);
    app.on_open_urls(move |urls| {
        let paths: Vec<PathBuf> = urls.iter().filter_map(|url| path_from_url(url)).collect();
        if !paths.is_empty() {
            // The app is quitting when nothing listens.
            url_tx
                .unbounded_send(LaunchCommand::SystemPaths(paths))
                .unwrap_or_default();
        }
    });
    app.run(move |cx| {
        gpui_kit::init(cx);
        viewer::init(cx);
        load_user_command_stores(store.as_ref(), cx);
        // Closing the window quits, as ⌘Q does: `open_main_window` makes
        // its close button quit, keeping the window for the quit's save.
        cx.spawn(async move |cx| {
            let mut main_window: MainWindowSlot = None;
            if asked.is_empty() {
                #[cfg(target_os = "macos")]
                let first = initial_open_urls(&mut batches, cx).await;
                #[cfg(not(target_os = "macos"))]
                let first = batches.try_recv().ok();
                match first {
                    Some(LaunchCommand::SystemPaths(paths)) => {
                        handle_system_paths(
                            paths,
                            &mut main_window,
                            store.as_ref(),
                            &handed_over,
                            cx,
                        )
                        .await;
                    }
                    Some(LaunchCommand::OpenInFull { path, close_quick }) => {
                        ensure_workspace(vec![path], &mut main_window, store.as_ref(), cx).await;
                        let _closed = close_quick.update(cx, |_, window, _| window.remove_window());
                    }
                    None => {
                        ensure_workspace(Vec::new(), &mut main_window, store.as_ref(), cx).await;
                    }
                }
            } else {
                handle_system_paths(asked, &mut main_window, store.as_ref(), &handed_over, cx)
                    .await;
            }
            // Come to the front when launched from a terminal too. An
            // occluded window does not draw.
            cx.update(|cx| cx.activate(true));
            while let Some(command) = batches.next().await {
                match command {
                    LaunchCommand::SystemPaths(paths) => {
                        handle_system_paths(
                            paths,
                            &mut main_window,
                            store.as_ref(),
                            &handed_over,
                            cx,
                        )
                        .await;
                    }
                    LaunchCommand::OpenInFull { path, close_quick } => {
                        ensure_workspace(vec![path], &mut main_window, store.as_ref(), cx).await;
                        // The window is gone only as the app quits.
                        let _closed = close_quick.update(cx, |_, window, _| window.remove_window());
                    }
                }
            }
        })
        .detach();
    });
    ExitCode::SUCCESS
}

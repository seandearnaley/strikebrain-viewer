//! The Strikebrain Viewer application: GPUI views over the explorer engine.

mod app;
mod assets;
pub(crate) mod audio;
mod columns;
pub(crate) mod commands;
mod context_menu;
mod drag;
mod explorer_panel;
pub(crate) mod file_ops;
pub mod keys;
mod launch;
pub(crate) mod mcp;
mod menus;
pub(crate) mod metadata;
mod pdf;
mod persist;
mod quick;
mod row;
mod search;
mod secret;
mod stage;
mod state;
#[cfg(test)]
mod testing;
mod theme;
mod title_bar;
mod update;
pub(crate) mod video;

pub use app::{AppView, EXPLORER_MIN_WIDTH, EXPLORER_WIDTH, SAVE_DELAY, STAGE_MIN_WIDTH, Session};
pub use assets::AppAssets;
pub use audio::AudioOutput;
pub use commands::KEYMAP_FILE_VAR;
pub use drag::ExternalDragProbe;
pub use file_ops::{ClipboardBackend, TrashBackend};
pub use launch::{open_main_window, open_quick_window, path_from_url, single_file_target};
pub use mcp::{MCP_INSTANCE_VAR, MCP_SUBCOMMAND, McpAccessMode, run_cli_mcp};
pub use pdf::{DRAW_PDF_PAGES, draw_pdf_pages, draw_pdf_pages_with};
pub use persist::{
    APP_ID, Plan, STATE_FILE_VAR, Saved, SavedConcept, SavedSeed, SavedSmartView, SavedView,
    SavedWindow, StateStore, fit, plan_launch,
};
pub use quick::{OpenFullCallback, QuickView, quick_window_size};
pub use search::{
    CLI_SEARCH_SUBCOMMAND, ComputeMode, FolderIndexPolicy, IndexingResources, MediaIndexing,
    ModelProfile, SearchMode, SearchSettings, SeedPolarity, Sensitivity, VisionDetail,
    run_cli_search,
};
pub use stage::ocr::{ImageOcr, ImageText, NormRect, OcrLine, OcrWord};
pub use stage::{GalleryProbe, StageProbe};
pub use state::{
    AppState, FOLLOW_SETTLE_DELAY, FolderLayout, Launch, SLOW_DELETE, ScanStatus, StageView,
    StateOptions, TILE_SIZE_DEFAULT, TILE_SIZE_MAX, TILE_SIZE_MIN, TileCrop, WelcomeTips,
};
pub use theme::Appearance;
pub use update::{Owner, UpdateOptions, UpdateSettings};

use gpui_kit::{App, BorrowAppContext as _, QuitMode};

/// Sets the app up: key bindings, the Quit and About actions, the menu bar
/// and brainstrike's theme. Call once, after `gpui_kit::init` and before
/// opening a window.
pub fn init(cx: &mut App) {
    cx.set_quit_mode(QuitMode::Explicit);
    commands::KeymapState::init(None, cx);
    commands::FrecencyState::init(None, cx);
    cx.on_action(|_: &keys::Quit, cx| app::file_ops::leave::quit(cx));
    cx.on_action(menus::about);
    cx.on_action(|_: &keys::Hide, cx| cx.hide());
    cx.on_action(|_: &keys::HideOthers, cx| cx.hide_other_apps());
    cx.on_action(|_: &keys::ShowAll, cx| cx.unhide_other_apps());
    cx.on_app_quit(|_| async {
        search::unload_all();
    })
    .detach();
    menus::reinstall(cx);
    cx.observe_global::<Appearance>(menus::reinstall).detach();
    theme::install(cx);
}

pub fn load_user_command_stores(store: Option<&StateStore>, cx: &mut App) {
    if cx.has_global::<commands::KeymapState>() {
        cx.update_global::<commands::KeymapState, _>(|state, _| {
            state.set_store(commands::KeymapStore::of(store));
        });
        commands::KeymapState::apply_global(cx);
    }
    if cx.has_global::<commands::FrecencyState>() {
        cx.update_global::<commands::FrecencyState, _>(|state, _| {
            let history = store.map(|store| store.command_history.clone());
            state.set_store(history.map(commands::FrecencyStore::at));
        });
    }
    menus::reinstall(cx);
}

pub fn load_keymap_file(path: std::path::PathBuf, cx: &mut App) {
    if cx.has_global::<commands::KeymapState>() {
        cx.update_global::<commands::KeymapState, _>(|state, _| {
            state.set_store(Some(commands::KeymapStore::at(path)));
        });
        commands::KeymapState::apply_global(cx);
    }
}

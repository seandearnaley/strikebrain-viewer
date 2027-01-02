//! The root view: the window's title bar above the explorer and the stage
//! side by side, and keyboard focus moving between the panes: filter, tree,
//! stage. While presenting, the same stage alone, fullscreen, with no bar.
//!
//! Both panes are embedded as cached views: a frame reuses a pane's last
//! drawing unless that pane notified, so a key in the tree never rebuilds
//! the stage, and redrawing the bar leaves both panes' drawings alone.
//!
//! The split's sizes live in an entity this view owns rather than in the
//! split element's own state, which lasts only while the split is drawn:
//! so the explorer keeps its width while the presentation hides it, or the
//! person does. Hidden, the explorer is left out of the layout and the
//! stage laid out alone below the bar, as the presentation lays it out.
//!
//! With a [`StateStore`] the view saves itself: half a second after a
//! change (at most one save per half second), and when the app quits. A
//! save copies the state out on the UI thread, cheaply, and names, encodes
//! and writes it on the background executor.
//!
//! With update options the view owns an updater: it saves the updater's two
//! settings, shows its offer in the bar, handles Check for Updates…, Check
//! Automatically and the bar's button, and shows a manual check's answer in
//! the system's alert.

pub(crate) mod file_ops;
mod move_dialog;

use std::path::PathBuf;
use std::time::Duration;

use gpui_kit::component::{
    ActiveTheme as _, ResizablePanelEvent, ResizableState, WindowExt as _, h_resizable,
    resizable_panel, v_flex,
};
use gpui_kit::{
    App, AppContext as _, Bounds, ClipboardItem, Context, DragMoveEvent, Entity, ExternalPaths,
    FileDropEvent, Focusable as _, IntoElement, MouseButton, MouseUpEvent, NavigationDirection,
    ParentElement as _, Pixels, Render, SharedString, StyleRefinement, Styled as _, Subscription,
    Task, TestSupportExt as _, Window, WindowBounds, div, prelude::*, px,
};

use crate::explorer_panel::{ExplorerFocus, ExplorerPanel, IndexEvent};
use crate::keys::{
    AddFolder, AppearanceDark, AppearanceLight, AppearanceSystem, CheckForUpdates, CollapseAll,
    CompareSelected, CopyPath, DeselectAll, ExpandAll, FindInFile, FocusExplorer, FocusFilter,
    FocusSidebarFilter, FolderAtlasView, FolderGalleryView, FolderListView, FolderStorageView,
    GoBack, GoForward, InstallUpdate, ManageContentSearch, Minimize, NextPane, OpenCommandPalette,
    OpenKeyboardShortcuts, OpenMcpControlCenter, OpenQuickOpen, OpenSearch, PreviousPane, Refresh,
    Reveal, SelectAllFiles, SelectFile, ShowUpdate, StartPresenting, ToggleCheckAutomatically,
    ToggleFollowFolder, ToggleFullScreen, ToggleInspector, ToggleRelated, ToggleShowIgnored,
    ToggleSidebar, ToggleWelcomeTips, Zoom, ZoomIn, ZoomOut, ZoomReset,
};
use crate::menus::{self, MenuBar};
use crate::persist::{SavedView, SavedWindow, Snapshot, StateStore};
use crate::stage::search::StageSearchEvent;
use crate::stage::{GalleryProbe, Stage, StageProbe};
use crate::state::{
    AppState, FileOpRequest, FolderLayout, Launch, StateEvent, StateOptions, TileCrop,
};
use crate::theme::{self, Appearance};
use crate::title_bar;
use crate::update::{How, Offer, UpdateEvent, UpdateOptions, UpdateSettings, Updater};

/// Starting width of the explorer pane, in pixels.
pub const EXPLORER_WIDTH: f32 = 300.0;

/// Narrowest width the explorer pane can be dragged to, in pixels.
pub const EXPLORER_MIN_WIDTH: f32 = 220.0;

/// Narrowest width the stage keeps beside the explorer, in pixels.
pub const STAGE_MIN_WIDTH: f32 = 220.0;

/// How long a change waits before it is saved; changes meanwhile ride
/// along with it.
pub const SAVE_DELAY: Duration = Duration::from_millis(500);

/// What a window brings back from a saved state, where it saves, whether
/// it follows its folders on disk, and whether it checks for updates. The
/// default does none of these.
#[derive(Debug, Default)]
pub struct Session {
    /// Persistent model and index storage. Tests supply an isolated directory.
    pub search_dir: Option<PathBuf>,
    /// Persistent bounded disk cache for gallery and search thumbnails.
    /// `None` disables disk persistence (the default in tests).
    pub thumbnail_cache_dir: Option<PathBuf>,
    /// Search only on demand when automatic library indexing is paused.
    pub indexing_paused: bool,
    /// Explicitly chosen semantic model profile (`None` auto-selects Balanced Q8 or an installed pack).
    pub model_profile: Option<crate::ModelProfile>,
    /// Preferred compute mode for local embeddings (`Auto` GPU or `Cpu`).
    pub compute_mode: crate::ComputeMode,
    pub indexing_resources: crate::IndexingResources,
    /// Whether multimodal media indexing (images, audio, video) is enabled.
    pub media_indexing: crate::MediaIndexing,
    /// Vision soft-token budget for still images.
    pub vision_detail: crate::VisionDetail,
    /// Use a native worker pool when benchmarking in a window with a simulated executor.
    pub index_executor: Option<fn() -> gpui_kit::BackgroundExecutor>,
    /// The saved view of the folders being opened.
    pub view: Option<SavedView>,
    /// The preferred folder layout, including for newly opened folders.
    pub folder_layout: FolderLayout,
    /// The preferred minimum tile width for gallery and folder grids.
    pub tile_size: Option<f32>,
    /// The preferred thumbnail crop mode for gallery and folder grids.
    pub tile_crop: TileCrop,
    /// The explorer's saved width, in pixels.
    pub explorer_width: Option<f32>,
    /// The explorer was hidden.
    pub explorer_hidden: bool,
    /// The window's colour appearance preference.
    pub appearance: Appearance,
    /// Pinned semantic Smart Views shown in the sidebar (`STR-69`).
    pub smart_views: Vec<crate::persist::SavedSmartView>,
    /// Saved Personal Concepts shown in the sidebar (`STR-106`).
    pub concepts: Vec<crate::persist::SavedConcept>,
    pub folder_index_policies: std::collections::BTreeMap<PathBuf, crate::FolderIndexPolicy>,
    pub welcome_tips: crate::WelcomeTips,
    pub mcp_mode: crate::McpAccessMode,
    pub mcp_mode_once: Option<crate::McpAccessMode>,
    pub mcp_instance_path: Option<PathBuf>,
    /// Where to save. `None` saves nothing.
    pub store: Option<StateStore>,
    /// Rescan a folder when it changes on disk.
    pub watch: bool,
    /// Where playback is heard: nowhere, unless told.
    pub audio_output: crate::AudioOutput,
    pub image_ocr: crate::ImageOcr,
    pub trash_backend: crate::TrashBackend,
    pub clipboard_backend: crate::ClipboardBackend,
    /// The bounds the window opened with, as [`SavedWindow`] holds them:
    /// what a fullscreen window is saved with until it has been windowed.
    pub opened_at: Option<Bounds<Pixels>>,
    /// The saved update settings: what the updater starts with, and what a
    /// save writes while no updater runs.
    pub update_settings: UpdateSettings,
    /// Check for updates and offer them, as these options say. `None`
    /// checks nothing, and the update commands show disabled.
    pub updates: Option<UpdateOptions>,
}

impl Session {
    fn take_state_options(&mut self) -> StateOptions {
        StateOptions {
            view: self.view.take(),
            folder_layout: self.folder_layout,
            tile_size: self.tile_size,
            tile_crop: self.tile_crop,
            watch: self.watch,
            scan_cache: self.store.as_ref().map(|store| store.scan_cache.clone()),
            smart_views: std::mem::take(&mut self.smart_views),
            concepts: std::mem::take(&mut self.concepts),
            trash_backend: self.trash_backend.clone(),
            clipboard_backend: self.clipboard_backend,
            welcome_tips: self.welcome_tips,
            quiet: self
                .store
                .as_ref()
                .map_or_default(StateStore::own_files)
                .into_iter()
                .chain(self.search_dir.clone())
                .chain(self.thumbnail_cache_dir.clone())
                .collect(),
        }
    }
}

/// What the root view knows of the window's fullscreen.
#[derive(Clone, Copy, Debug, Default)]
struct Fullscreen {
    /// Whether the presentation made the window fullscreen, so leaving it
    /// should make the window windowed again. Cleared when the person
    /// takes the window out of that fullscreen themselves.
    entered: bool,
    /// Whether the window was fullscreen when its bounds last changed.
    was: bool,
}

/// A pane that takes keyboard focus, in Tab order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pane {
    Filter,
    Tree,
    Stage,
}

/// Active platform file drag hovering over the window (`STR-56`, `STR-59`, `STR-61`).
#[derive(Clone, Debug)]
struct ExternalDrag {
    paths: Vec<PathBuf>,
}

/// The root view: the title bar on top, explorer on the left, stage on the
/// right. Owns the [`AppState`] all three show, keeps the window title on
/// the stage's or the app's, handles ⌘O, ⌘F, moving between panes and the
/// menu bar's commands, hides and shows the explorer, follows the
/// presentation, saves the state, and owns the updater.
pub struct AppView {
    state: Entity<AppState>,
    explorer: Entity<ExplorerPanel>,
    stage: Entity<Stage>,
    /// The sizes of the explorer and the stage beside it.
    split: Entity<ResizableState>,
    /// The explorer's width when the split is first laid out, fitted to
    /// the window.
    explorer_width: Pixels,
    /// Whether the explorer is hidden: the stage has the window below the
    /// bar. The split keeps the explorer's width meanwhile.
    explorer_hidden: bool,
    /// The explorer's width as last seen from the split, only to tell when
    /// it moved and the bar must redraw; the bar itself is drawn from
    /// [`AppView::explorer_width`].
    bar_width: Option<Pixels>,
    /// The title last given to the window.
    title: Option<SharedString>,
    /// Whether the window is laid out for the presentation: follows
    /// [`AppState::is_presenting`].
    presenting: bool,
    /// What the view knows of the window's fullscreen.
    fullscreen: Fullscreen,
    /// Where the window is, as last reported.
    window: Option<SavedWindow>,
    /// The window's place while windowed, as a window opens with it: the
    /// top-left corner of its frame and the size of its content. Kept
    /// while fullscreen, which is saved as the window to return to.
    windowed: Option<Bounds<Pixels>>,
    /// Where the state is saved, if anywhere.
    store: Option<StateStore>,
    /// The save waiting for its delay. While it waits, changes add nothing.
    save_task: Option<Task<()>>,
    /// Checks for updates and offers them, when this window does.
    updater: Option<Entity<Updater>>,
    /// The update settings to save: the session's, then the updater's as
    /// last seen. A change is saved.
    update_settings: UpdateSettings,
    /// Active platform file drag over the window (cleared on exit, drop, or presentation).
    external_drag: Option<ExternalDrag>,
    file_op_running: bool,
    pending_file_ops: std::collections::VecDeque<file_ops::QueuedFileOp>,
    leaving: file_ops::leave::Leaving,
    mcp: crate::mcp::McpHost,
    chosen_mcp_mode: crate::McpAccessMode,
    palette_command_cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    palette_command_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl std::fmt::Debug for AppView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppView")
            .field("title", &self.title)
            .finish_non_exhaustive()
    }
}

impl AppView {
    /// Builds the window's content and starts what `launch` asks for. The
    /// tree takes keyboard focus. Nothing is restored or saved, and no
    /// folder is followed on disk.
    pub fn new(launch: Launch, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::with_session(launch, Session::default(), window, cx)
    }

    /// Builds the window's content as [`AppView::new`] does, restoring,
    /// saving, following the folders and checking for updates as `session`
    /// says. A session saved
    /// with the explorer hidden opens with it hidden and the stage focused,
    /// unless there is nothing to open: the empty state is in the explorer.
    pub fn with_session(
        launch: Launch,
        session: Session,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::build(launch, None, session, window, cx)
    }

    /// Like [`AppView::with_session`], starting deferred launch path resolution
    /// inside [`AppState`] before computing initial sidebar visibility so a
    /// session saved with the explorer hidden stays hidden on relaunch.
    pub(crate) fn with_deferred_launch(
        folders: Vec<PathBuf>,
        saved: Option<crate::persist::Saved>,
        session: Session,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::build(Launch::Empty, Some((folders, saved)), session, window, cx)
    }

    fn build(
        launch: Launch,
        deferred: Option<(Vec<PathBuf>, Option<crate::persist::Saved>)>,
        mut session: Session,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        theme::set_appearance(session.appearance, window, cx);
        let deferred_store = session.store.clone();
        let app_state = cx.new(|cx| {
            let mut state = AppState::with_options(launch, session.take_state_options(), cx);
            if let Some((folders, saved)) = deferred {
                state.start_deferred_launch(folders, saved, deferred_store, cx);
            }
            state
        });
        let explorer_hidden = session.explorer_hidden && !app_state.read(cx).is_empty();
        let stage = cx.new(|cx| Stage::new(app_state.clone(), &session, window, cx));
        let stage_focus = stage.focus_handle(cx);
        let stage_search = stage.read(cx).search().clone();
        let explorer =
            cx.new(|cx| ExplorerPanel::new(app_state.clone(), stage_focus, &session, window, cx));
        let split = cx.new(|_| ResizableState::default());
        let update_settings = session.update_settings;
        let updater = session
            .updates
            .map(|options| cx.new(|cx| Updater::new(options, update_settings, cx)));
        let mut subscriptions =
            Self::wire_subscriptions(&app_state, &explorer, &stage_search, &split, window, cx);
        if let Some(updater) = &updater {
            subscriptions.extend(Self::follow_updater(updater, window, cx));
        }
        if explorer_hidden {
            window.focus(&stage.focus_handle(cx), cx);
        } else {
            window.focus(&explorer.focus_handle(cx), cx);
        }

        let mcp_mode = session.mcp_mode_once.unwrap_or(session.mcp_mode);
        let mcp_instance_path = session.mcp_instance_path.take();
        let mut view = Self {
            state: app_state,
            explorer,
            stage,
            split,
            explorer_width: px(fit_explorer(
                session.explorer_width.unwrap_or(EXPLORER_WIDTH),
                window.viewport_size().width.as_f32(),
            )),
            explorer_hidden,
            bar_width: None,
            title: None,
            presenting: false,
            fullscreen: Fullscreen {
                entered: false,
                was: window.is_fullscreen(),
            },
            window: None,
            windowed: session.opened_at,
            store: session.store,
            save_task: None,
            updater,
            update_settings,
            external_drag: None,
            file_op_running: false,
            pending_file_ops: std::collections::VecDeque::new(),
            leaving: file_ops::leave::Leaving::default(),
            mcp: crate::mcp::McpHost::new(mcp_instance_path),
            chosen_mcp_mode: session.mcp_mode,
            palette_command_cancel: None,
            palette_command_task: None,
            _subscriptions: subscriptions,
        };
        if mcp_mode != crate::McpAccessMode::Off {
            view.mcp.set_mode(mcp_mode, window, cx);
        }
        view.window = Some(view.place(window, cx));
        view.sync_title(window, cx);
        view.sync_menus(cx);
        view
    }

    fn wire_subscriptions(
        app_state: &Entity<AppState>,
        explorer: &Entity<ExplorerPanel>,
        stage_search: &Entity<crate::stage::search::StageSearch>,
        split: &Entity<ResizableState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Subscription> {
        vec![
            cx.subscribe_in(
                explorer,
                window,
                |this, _, event: &IndexEvent, window, cx| {
                    this.stage
                        .update(cx, |stage, cx| stage.forward_index_event(event, window, cx));
                },
            ),
            cx.subscribe(stage_search, |this, _, event: &StageSearchEvent, cx| {
                this.explorer.update(cx, |panel, cx| match event {
                    StageSearchEvent::DownloadModel => panel.start_model_download(cx),
                    StageSearchEvent::DownloadMedia => panel.start_media_download(cx),
                    StageSearchEvent::RetryDownload => panel.retry_download(cx),
                    StageSearchEvent::CancelDownload => panel.cancel_model_download(cx),
                });
            }),
            cx.observe_in(app_state, window, |this, _, window, cx| {
                if this.explorer_hidden && this.state.read(cx).is_empty() {
                    this.show_explorer(window, cx);
                }
                let shows_search = this.state.read(cx).shows_search();
                this.explorer
                    .update(cx, |panel, _| panel.set_search_listening(shows_search));
                this.sync_title(window, cx);
                this.sync_presentation(window, cx);
                this.sync_menus(cx);
                this.schedule_save(cx);
                // The bar shows the state.
                cx.notify();
            }),
            cx.subscribe_in(
                app_state,
                window,
                |this, _, event: &StateEvent, window, cx| {
                    // Adding a folder shows it: its row is what adding shows.
                    if *event == StateEvent::FolderAdded {
                        this.show_explorer(window, cx);
                    }
                },
            ),
            cx.subscribe_in(
                app_state,
                window,
                |this, _, request: &FileOpRequest, window, cx| {
                    this.handle_file_op_request(request, window, cx);
                },
            ),
            cx.observe_window_appearance(window, |_, window, cx| {
                if Appearance::current(cx) == Appearance::System {
                    theme::follow_system(window, cx);
                }
            }),
            cx.observe_global::<Appearance>(|this, cx| {
                this.schedule_save(cx);
                cx.notify();
            }),
            cx.observe_window_bounds(window, |this, window, cx| {
                this.follow_fullscreen(window);
                this.fit_split(window, cx);
                this.window = Some(this.place(window, cx));
                this.schedule_save(cx);
            }),
            cx.subscribe(split, |this, _, _: &ResizablePanelEvent, cx| {
                this.schedule_save(cx);
            }),
            // The bar's explorer part follows the split while it is dragged.
            // The split notifies whenever a panel's bounds change, a move as
            // well as a resize (a taller window, the stage's edge in a drag),
            // so this redraws the bar only when the explorer's width moved.
            cx.observe(split, |this, split, cx| {
                let width = split.read(cx).sizes().first().copied();
                if width != this.bar_width {
                    this.bar_width = width;
                    cx.notify();
                }
            }),
            cx.on_focus_lost(window, Self::recover_focus),
            cx.on_app_quit(|this, cx| {
                this.cancel_palette_command();
                this.mcp.stop();
                let saved = this.save(cx);
                async move {
                    if let Some(saved) = saved {
                        saved.await;
                    }
                }
            }),
        ]
    }

    /// Follows `updater`: saves its settings when they change, keeps the
    /// menu bar's Check Automatically and the bar's offer on it, and shows
    /// a manual check's answer.
    fn follow_updater(
        updater: &Entity<Updater>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> [Subscription; 2] {
        [
            cx.observe(updater, |this, updater, cx| {
                let settings = {
                    let updater = updater.read(cx);
                    UpdateSettings {
                        automatic: updater.automatic(),
                        last_check: updater.last_check(),
                    }
                };
                if settings != this.update_settings {
                    this.update_settings = settings;
                    this.schedule_save(cx);
                }
                this.sync_menus(cx);
                // The bar shows the offer.
                cx.notify();
            }),
            cx.subscribe_in(
                updater,
                window,
                |this, _, event: &UpdateEvent, window, cx| match event {
                    UpdateEvent::Ready(offer) => this.open_update_dialog(offer.clone(), window, cx),
                    other => menus::update_alert(other, window, cx),
                },
            ),
        ]
    }

    /// The shared application state.
    #[must_use]
    pub fn state(&self) -> &Entity<AppState> {
        &self.state
    }

    pub(crate) fn explorer_entity(&self) -> &Entity<ExplorerPanel> {
        &self.explorer
    }

    pub(crate) fn stage_entity(&self) -> &Entity<Stage> {
        &self.stage
    }

    #[must_use]
    pub fn mcp_mode(&self) -> crate::McpAccessMode {
        self.mcp.mode()
    }

    #[must_use]
    pub fn mcp_port(&self) -> Option<u16> {
        self.mcp.port()
    }

    pub(crate) fn mcp_host(&self) -> &crate::mcp::McpHost {
        &self.mcp
    }

    pub fn set_mcp_mode(
        &mut self,
        mode: crate::McpAccessMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.mcp.set_mode(mode, window, cx);
        self.chosen_mcp_mode = mode;
        self.schedule_save(cx);
        cx.notify();
    }

    pub(crate) fn mcp_server_ended(&mut self, cx: &mut Context<Self>) {
        self.mcp.server_ended();
        cx.notify();
    }

    pub(crate) fn stop_mcp(&mut self) {
        self.cancel_palette_command();
        self.mcp.stop();
    }

    pub(crate) fn mcp_status_json(&self) -> serde_json::Value {
        self.mcp.status_json()
    }

    pub(crate) fn record_mcp_audit(
        &mut self,
        method: &str,
        target: &str,
        ok: bool,
        detail: String,
        cx: &mut Context<Self>,
    ) {
        self.mcp.record_audit(method, target, ok, detail);
        cx.notify();
    }

    pub(crate) fn focus_pane_by_arg(
        &mut self,
        pane: crate::commands::params::PaneArg,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::commands::params::PaneArg;
        match pane {
            PaneArg::Filter => {
                self.show_explorer(window, cx);
                self.focus_pane(Pane::Filter, window, cx);
            }
            PaneArg::Tree => {
                self.show_explorer(window, cx);
                self.focus_pane(Pane::Tree, window, cx);
            }
            PaneArg::Stage => self.focus_pane(Pane::Stage, window, cx),
        }
    }

    fn cancel_palette_command(&mut self) {
        if let Some(cancel) = self.palette_command_cancel.take() {
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.palette_command_task = None;
    }

    pub(crate) fn execute_palette_command(
        &mut self,
        cmd_id: &str,
        params: serde_json::Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if crate::commands::dispatch::is_background_command(cmd_id) {
            let prepared = match crate::commands::dispatch::try_prepare_background_command(
                self,
                cmd_id,
                params,
                crate::commands::dispatch::CommandCaller::Ui,
                cx,
            ) {
                Ok(prepared) => prepared,
                Err(err) => {
                    file_ops::push_error_toast(&err, window, cx);
                    return;
                }
            };
            if let Some(prepared) = prepared {
                self.cancel_palette_command();
                let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let cancel_bg = std::sync::Arc::clone(&cancel);
                self.palette_command_cancel = Some(std::sync::Arc::clone(&cancel));
                self.palette_command_task = Some(cx.spawn_in(window, async move |this, cx| {
                    let result = cx
                        .background_spawn(async move {
                            crate::commands::dispatch::run_prepared_background_command(
                                prepared, &cancel_bg,
                            )
                        })
                        .await;
                    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                        return;
                    }
                    let _alive = this.update_in(cx, |app, window, cx| {
                        app.palette_command_task = None;
                        app.palette_command_cancel = None;
                        match result {
                            Ok(out) => {
                                let _outcome =
                                    crate::commands::dispatch::finalize_background_command(
                                        app, out, cx,
                                    );
                            }
                            Err(err) => file_ops::push_error_toast(&err, window, cx),
                        }
                    });
                }));
            }
            return;
        }
        let run = crate::commands::dispatch::execute(
            self,
            cmd_id,
            params,
            crate::commands::dispatch::CommandCaller::Ui,
            window,
            cx,
        );
        if let Err(err) = run {
            file_ops::push_error_toast(&err, window, cx);
        }
    }

    pub(crate) fn open_command_palette(
        &mut self,
        mode: crate::commands::palette::PaletteMode,
        initial_query: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.presenting {
            return;
        }
        let exec_app = cx.weak_entity();
        let state = self.state.clone();
        let launch = crate::commands::palette::PaletteLaunch {
            mode,
            initial_query,
            has_media: self.stage.read(cx).has_active_media(),
            indexing_resources: self.explorer.read(cx).search_settings().resources,
        };
        crate::commands::palette::open(
            state,
            launch,
            move |cmd_id, params, window, cx| {
                let _alive = exec_app.update(cx, |app, cx| {
                    app.execute_palette_command(cmd_id, params, window, cx);
                });
            },
            window,
            cx,
        );
    }

    pub(crate) fn open_shortcuts_manager(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.presenting {
            return;
        }
        let app_weak = cx.weak_entity();
        crate::commands::shortcuts_dialog::open(
            move |cx| {
                let _alive = app_weak.update(cx, |_, cx| {
                    menus::reinstall(cx);
                    cx.notify();
                });
            },
            window,
            cx,
        );
    }

    pub(crate) fn open_mcp_control_center(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.presenting {
            return;
        }
        crate::mcp::dialog::open(cx.weak_entity(), window, cx);
    }

    /// What the stage holds and how often it has rendered: a probe that
    /// tests use to see that work in the explorer leaves the stage alone
    /// and that its caches stay within their budgets.
    #[must_use]
    pub fn stage_probe(&self, cx: &App) -> StageProbe {
        self.stage.read(cx).probe(cx)
    }

    /// What the gallery holds: its layout, the rows it drew and its cache
    /// of thumbnails.
    #[must_use]
    pub fn gallery_probe(&self, cx: &App) -> GalleryProbe {
        self.stage.read(cx).gallery_probe(cx)
    }

    /// The title this view gave the window: the stage's title, or the
    /// application's name while the stage is blank.
    #[must_use]
    pub fn title(&self) -> Option<&SharedString> {
        self.title.as_ref()
    }

    /// The explorer's width as laid out, in pixels; before the first
    /// layout, the width it starts at.
    #[must_use]
    pub fn explorer_width(&self, cx: &App) -> f32 {
        self.split
            .read(cx)
            .sizes()
            .first()
            .copied()
            .filter(|width| *width > px(0.))
            .unwrap_or(self.explorer_width)
            .as_f32()
    }

    /// Whether the explorer is hidden.
    #[must_use]
    pub fn explorer_hidden(&self) -> bool {
        self.explorer_hidden
    }

    /// Opens `paths` beside the folders on screen: the system's "Open
    /// With", and folders or files dropped on the Dock icon. A file shows
    /// on the stage, in a folder that lists it or as a row of its own;
    /// several files show as the gallery.
    pub fn open_paths(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        self.open_paths_at(paths, None, cx);
    }

    fn open_paths_at(
        &mut self,
        paths: Vec<PathBuf>,
        insert_at: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        self.state.update(cx, |state, cx| {
            state.open_paths_at(paths, insert_at, cx);
        });
    }

    fn external_drag_move(
        &mut self,
        event: &DragMoveEvent<ExternalPaths>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.presenting {
            return;
        }
        let paths = event.drag(cx).paths().to_vec();
        let changed = self
            .external_drag
            .as_ref()
            .is_none_or(|active| active.paths != paths);
        self.external_drag = Some(ExternalDrag { paths });
        if !self.explorer_hidden {
            let position = event.event.position;
            self.explorer.update(cx, |explorer, cx| {
                explorer.update_external_drop(position, cx);
            });
        }
        if changed {
            cx.notify();
        }
    }

    fn external_drag_exit(&mut self, _: &FileDropEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.external_drag.take().is_some() {
            self.explorer.update(cx, ExplorerPanel::clear_external_drop);
            cx.notify();
        }
    }

    fn external_drag_drop(
        &mut self,
        event: &MouseUpEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.presenting {
            if self.external_drag.take().is_some() {
                self.explorer.update(cx, ExplorerPanel::clear_external_drop);
                cx.notify();
            }
            return;
        }
        if event.button != MouseButton::Left || !cx.has_active_drag() {
            return;
        }
        let Some(drag) = self.external_drag.take() else {
            return;
        };
        let _stopped = cx.stop_active_drag(window);
        cx.stop_propagation();
        let insert_at = if self.explorer_hidden {
            None
        } else {
            self.explorer.update(cx, |explorer, cx| {
                explorer.take_external_drop_slot(event.position, cx)
            })
        };
        self.open_paths_at(drag.paths, insert_at, cx);
        cx.notify();
    }

    fn render_drop_overlay(&self, cx: &Context<Self>) -> Option<gpui_kit::AnyElement> {
        if self.presenting || self.external_drag.is_none() {
            return None;
        }
        let theme = cx.theme();
        let tint = theme
            .primary
            .opacity(if theme.is_dark() { 0.08 } else { 0.06 });
        let border = theme.primary.opacity(0.75);
        Some(
            div()
                .id("drop-overlay")
                .test_support()
                .absolute()
                .inset_0()
                .bg(tint)
                .p(px(2.))
                .on_file_drop_exit(cx.listener(Self::external_drag_exit))
                .child(
                    div()
                        .size_full()
                        .rounded(theme.radius_lg)
                        .border_2()
                        .border_color(border),
                )
                .into_any_element(),
        )
    }

    fn sync_title(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let title = self.state.read(cx).window_title();
        if self.title.as_ref() != Some(&title) {
            window.set_window_title(&title);
            self.title = Some(title);
        }
    }

    fn select_file(&mut self, _: &SelectFile, _: &mut Window, cx: &mut Context<Self>) {
        self.stage.update(cx, Stage::toggle_check);
    }

    /// Keeps the menu bar's Show Ignored check on the state, its Hide or
    /// Show Sidebar on the explorer, and its Check Automatically check on
    /// the updater.
    fn sync_menus(&mut self, cx: &mut Context<Self>) {
        let menu_bar = MenuBar {
            folder_layout: self.state.read(cx).folder_layout(),
            shows_ignored: self.state.read(cx).shows_ignored(),
            following_folder: if self.state.read(cx).is_following_folder() {
                menus::FollowMenu::Active
            } else {
                menus::FollowMenu::Off
            },
            explorer_hidden: self.explorer_hidden,
            panels: menus::MenuPanels {
                inspector: self.state.read(cx).shows_inspector(),
                related: self.state.read(cx).shows_related(),
            },
            check_updates: self
                .updater
                .as_ref()
                .is_some_and(|updater| updater.read(cx).automatic()),
            staged_check: self.state.read(cx).staged_check(),
        };
        if cx.try_global() != Some(&menu_bar) {
            menus::install(menu_bar, cx);
        }
    }

    /// Follows the presentation: the stage alone or beside the explorer,
    /// and the window fullscreen while presenting. Leaving restores the
    /// window's fullscreen state from before; if the window has left
    /// fullscreen meanwhile (the green button), it stays windowed. A
    /// presentation with no file left to show ends: a refresh removed the
    /// file and every gallery file.
    fn sync_presentation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (presenting, has_file) = {
            let state = self.state.read(cx);
            (state.is_presenting(), state.current().is_some())
        };
        if presenting && !has_file {
            // This runs again once the flag is down.
            return self.state.update(cx, AppState::stop_presenting);
        }
        if presenting == self.presenting {
            return;
        }
        self.presenting = presenting;
        if presenting {
            self.fullscreen.entered = !window.is_fullscreen();
            if self.fullscreen.entered {
                window.toggle_fullscreen();
            }
        } else {
            if std::mem::take(&mut self.fullscreen.entered) && window.is_fullscreen() {
                window.toggle_fullscreen();
            }
            // The split comes back.
            self.fit_split(window, cx);
        }
        cx.notify();
    }

    /// Narrows the explorer when the stage beside it would have less than
    /// its minimum: the window is never narrower than both panes at their
    /// narrowest, so the explorer gives way, and keeps its width otherwise.
    /// Only while the split is drawn: a width kept while the explorer is
    /// hidden or the stage presents is fitted when the split comes back.
    fn fit_split(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.explorer_hidden || self.presenting {
            return;
        }
        let width = self.explorer_width(cx);
        let fitted = fit_explorer(width, window.viewport_size().width.as_f32());
        if fitted >= width {
            return;
        }
        // What a split not laid out yet starts at.
        self.explorer_width = px(fitted);
        self.split.update(cx, |split, cx| {
            split.resize_panel(0, px(fitted), window, cx);
        });
    }

    /// Follows the window in and out of fullscreen, which changes its
    /// bounds. Once the person takes the window out of the fullscreen the
    /// presentation made (the green button, the system gesture), the
    /// window is theirs: leaving the presentation no longer changes it,
    /// even if they make it fullscreen again meanwhile.
    fn follow_fullscreen(&mut self, window: &Window) {
        let fullscreen = window.is_fullscreen();
        if self.presenting && self.fullscreen.entered && self.fullscreen.was && !fullscreen {
            self.fullscreen.entered = false;
        }
        self.fullscreen.was = fullscreen;
    }

    // Saving

    /// Where the window is, to restore, as a window opens with it: the
    /// top-left corner of its frame and the size of its content. (GPUI
    /// reports a window's frame, title bar included, but opens a window at
    /// the content size it is given, so saving the frame grew the window
    /// by its title bar at each launch.) Fullscreen is saved with the
    /// window it returns to; a fullscreen the presentation made is saved as
    /// that window.
    fn place(&mut self, window: &Window, cx: &App) -> SavedWindow {
        let bounds = if window.is_fullscreen() {
            let windowed = self
                .windowed
                .unwrap_or_else(|| window.window_bounds().get_bounds());
            if self.fullscreen.entered {
                WindowBounds::Windowed(windowed)
            } else {
                WindowBounds::Fullscreen(windowed)
            }
        } else {
            let content = Bounds::new(window.bounds().origin, window.viewport_size());
            self.windowed = Some(content);
            match window.window_bounds() {
                WindowBounds::Maximized(_) => WindowBounds::Maximized(content),
                _ => WindowBounds::Windowed(content),
            }
        };
        let display = window
            .display(cx)
            .and_then(|display| display.uuid().ok())
            .map(|uuid| uuid.to_string());
        SavedWindow { bounds, display }
    }

    /// Saves after [`SAVE_DELAY`], unless a save is already waiting: that
    /// one will take this change too.
    fn schedule_save(&mut self, cx: &mut Context<Self>) {
        if self.store.is_none() || self.save_task.is_some() {
            return;
        }
        let delay = cx.background_executor().timer(SAVE_DELAY);
        self.save_task = Some(cx.spawn(async move |this, cx| {
            delay.await;
            // Dropping this task's own handle ends it here, so the write
            // goes on alone.
            this.update(cx, |this, cx| {
                this.save_task = None;
                if let Some(write) = this.save(cx) {
                    write.detach();
                }
            })
            .unwrap_or_default();
        }));
    }

    /// Saves now: copies the state out here and writes it on the
    /// background executor. Returns the write, or `None` without a store.
    /// A write that fails leaves the last good file in place. Without an
    /// updater the update settings save as the session gave them.
    pub fn save(&mut self, cx: &mut Context<Self>) -> Option<Task<()>> {
        let store = self.store.clone()?;
        let view = self.state.read(cx).take_snapshot();
        let snapshot = Snapshot {
            view,
            explorer_width: Some(self.explorer_width(cx)),
            explorer_hidden: self.explorer_hidden,
            window: self.window.clone(),
            check_updates: self.update_settings.automatic,
            indexing_paused: self.explorer.read(cx).indexing_paused(),
            model_profile: self.explorer.read(cx).configured_model_profile(),
            compute_mode: self.explorer.read(cx).search_settings().compute,
            indexing_resources: self.explorer.read(cx).search_settings().resources,
            media_indexing: crate::MediaIndexing::from_bool(
                self.explorer.read(cx).search_settings().media_enabled,
            ),
            vision_detail: self.explorer.read(cx).search_settings().vision_detail,
            last_update_check: self.update_settings.last_check,
            appearance: Appearance::current(cx),
            smart_views: self.state.read(cx).smart_views().to_vec(),
            concepts: self.state.read(cx).concepts().to_vec(),
            folder_index_policies: self.explorer.read(cx).folder_index_policies(),
            welcome_tips: self.state.read(cx).welcome_tips(),
            mcp_mode: self.chosen_mcp_mode,
        };
        let ticket = store.ticket();
        Some(cx.background_spawn(async move {
            // A failed write leaves the last good file, and the next save
            // tries again; there is no one to tell.
            let _written = store.write(ticket, &snapshot.saved());
        }))
    }

    // Actions

    fn expand_all(&mut self, _: &ExpandAll, _: &mut Window, cx: &mut Context<Self>) {
        self.state.update(cx, AppState::expand_all);
    }

    fn collapse_all(&mut self, _: &CollapseAll, _: &mut Window, cx: &mut Context<Self>) {
        self.state.update(cx, AppState::collapse_all);
    }

    fn select_all_files(&mut self, _: &SelectAllFiles, _: &mut Window, cx: &mut Context<Self>) {
        self.state.update(cx, AppState::select_all);
    }

    fn deselect_all(&mut self, _: &DeselectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.state.update(cx, AppState::clear_selection);
    }

    fn go_back(&mut self, _: &GoBack, _: &mut Window, cx: &mut Context<Self>) {
        self.state.update(cx, AppState::go_back);
    }

    fn go_forward(&mut self, _: &GoForward, _: &mut Window, cx: &mut Context<Self>) {
        self.state.update(cx, AppState::go_forward);
    }

    fn add_folder_picker(&mut self, _: &AddFolder, _: &mut Window, cx: &mut Context<Self>) {
        self.state
            .update(cx, |_, cx| AppState::prompt_for_folders(cx));
    }

    fn start_presenting(
        &mut self,
        _: &StartPresenting,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.state.read(cx).can_present() {
            return;
        }
        window.focus(&self.stage.focus_handle(cx), cx);
        self.state.update(cx, AppState::start_presenting);
    }

    fn compare_selected(
        &mut self,
        _: &CompareSelected,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let paths = self.state.read(cx).selected_paths();
        let opened = self
            .state
            .update(cx, |state, cx| state.open_compare(paths, cx));
        if opened {
            let handle = self.stage.read(cx).compare_focus_handle(cx);
            window.focus(&handle, cx);
        }
    }

    fn toggle_show_ignored(
        &mut self,
        _: &ToggleShowIgnored,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.update(cx, AppState::toggle_show_ignored);
    }

    fn toggle_follow_folder(
        &mut self,
        _: &ToggleFollowFolder,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.update(cx, AppState::toggle_follow_folder);
    }

    fn refresh(&mut self, _: &Refresh, _: &mut Window, cx: &mut Context<Self>) {
        let rev = self.state.update(cx, AppState::refresh_with_rev);
        self.stage
            .update(cx, |stage, cx| stage.refresh_storage_all(rev, cx));
    }

    fn toggle_sidebar(&mut self, _: &ToggleSidebar, window: &mut Window, cx: &mut Context<Self>) {
        if self.explorer_hidden {
            return self.show_explorer(window, cx);
        }
        // Focus never stays in what hides.
        if matches!(
            self.focused_pane(window, cx),
            Some(Pane::Filter | Pane::Tree)
        ) {
            self.focus_pane(Pane::Stage, window, cx);
        }
        self.set_explorer_hidden(true, cx);
    }

    /// Shows the explorer if it is hidden, narrowed to leave the stage its
    /// minimum if the window narrowed meanwhile.
    fn show_explorer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.explorer_hidden {
            self.set_explorer_hidden(false, cx);
            self.fit_split(window, cx);
        }
    }

    fn set_explorer_hidden(&mut self, hidden: bool, cx: &mut Context<Self>) {
        self.explorer_hidden = hidden;
        self.sync_menus(cx);
        self.schedule_save(cx);
        cx.notify();
    }

    /// The file or folder a command about one acts on: what the stage shows
    /// or has selected while the stage holds focus, the focus row otherwise.
    fn pointed(&self, window: &Window, cx: &App) -> Option<PathBuf> {
        let on_stage = self.focused_pane(window, cx) == Some(Pane::Stage);
        if on_stage {
            let state = self.state.read(cx);
            let pane_stage = self.stage.read(cx);
            if state.shows_compare() {
                return pane_stage.active_compare_path(cx);
            }
            if state.shows_search() {
                // Never the file shown before: it is not on screen.
                return pane_stage.search().read(cx).selected_path();
            }
            let selected = pane_stage.storage_pointed(cx);
            if let Some(path) = selected.or_else(|| pane_stage.atlas_pointed(cx)) {
                return Some(path);
            }
            if let Some(node) = pane_stage.gallery_pointed(cx)
                && let Some(explorer) = state.explorer()
                && let Some(id) = explorer.tree().node(node)
            {
                return Some(explorer.tree().abs_path(id));
            }
        }
        self.state.read(cx).pointed(on_stage)
    }

    fn reveal(&mut self, _: &Reveal, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(path) = self.pointed(window, cx) {
            cx.reveal_path(&path);
        }
    }

    fn copy_path(&mut self, _: &CopyPath, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(path) = self.pointed(window, cx) {
            let text = path.to_string_lossy().into_owned();
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    // Updates: handled only with an updater.

    fn check_for_updates(&mut self, _: &CheckForUpdates, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(updater) = &self.updater {
            updater.update(cx, |updater, cx| updater.check(true, cx));
        }
    }

    fn toggle_check_automatically(
        &mut self,
        _: &ToggleCheckAutomatically,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(updater) = &self.updater {
            updater.update(cx, |updater, cx| {
                updater.set_automatic(!updater.automatic(), cx);
            });
        }
    }

    fn show_update(&mut self, _: &ShowUpdate, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(offer) = self
            .updater
            .as_ref()
            .and_then(|updater| updater.read(cx).offer().cloned())
        {
            self.open_update_dialog(offer, window, cx);
        }
    }

    fn open_update_dialog(&self, offer: Offer, window: &mut Window, cx: &mut Context<Self>) {
        if self.presenting || window.has_active_dialog(cx) {
            return;
        }
        let view = cx.weak_entity();
        crate::update::dialog::open(
            offer,
            move |window, cx| {
                let _alive = view.update(cx, |this, cx| {
                    this.install_update(&InstallUpdate, window, cx);
                });
            },
            window,
            cx,
        );
    }

    fn install_update(&mut self, _: &InstallUpdate, window: &mut Window, cx: &mut Context<Self>) {
        let Some(updater) = &self.updater else {
            return;
        };
        let restarts = updater
            .read(cx)
            .offer()
            .is_some_and(|offer| matches!(offer.how, How::Restart));
        if restarts {
            self.leave(file_ops::leave::Exit::Update, window, cx);
        } else {
            updater.update(cx, Updater::install);
        }
    }

    // Panes

    fn next_pane(&mut self, _: &NextPane, window: &mut Window, cx: &mut Context<Self>) {
        self.cycle_pane(true, window, cx);
    }

    fn previous_pane(&mut self, _: &PreviousPane, window: &mut Window, cx: &mut Context<Self>) {
        self.cycle_pane(false, window, cx);
    }

    fn open_search(&mut self, _: &OpenSearch, _: &mut Window, cx: &mut Context<Self>) {
        if self.state.read(cx).is_empty() {
            return;
        }
        self.state.update(cx, AppState::open_search);
    }

    fn manage_search(
        &mut self,
        _: &ManageContentSearch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.explorer
            .update(cx, |panel, cx| panel.manage_content(window, cx));
    }

    fn focus_filter(&mut self, _: &FocusFilter, window: &mut Window, cx: &mut Context<Self>) {
        if self.focused_pane(window, cx) == Some(Pane::Stage)
            && self.stage.read(cx).can_find_in_file()
        {
            self.stage
                .update(cx, |stage, cx| stage.open_find(window, cx));
            return;
        }
        self.focus_sidebar_filter(&FocusSidebarFilter, window, cx);
    }

    fn focus_sidebar_filter(
        &mut self,
        _: &FocusSidebarFilter,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_explorer(window, cx);
        self.focus_pane(Pane::Filter, window, cx);
    }

    fn find_in_file(&mut self, _: &FindInFile, window: &mut Window, cx: &mut Context<Self>) {
        if self.stage.read(cx).can_find_in_file() {
            self.stage
                .update(cx, |stage, cx| stage.open_find(window, cx));
        }
    }

    /// Esc from the file view or the gallery: the tree, unless the explorer
    /// is hidden, when focus stays where it is.
    fn focus_explorer(&mut self, _: &FocusExplorer, window: &mut Window, cx: &mut Context<Self>) {
        if self.explorer_hidden {
            return;
        }
        self.focus_pane(Pane::Tree, window, cx);
    }

    /// The element holding keyboard focus left the screen: a stage's view
    /// gave way to another, or an input closed. GPUI would then send every
    /// key, menu item and bar button to the window's root, above this view's
    /// handlers, so a pane that is on screen takes focus.
    fn recover_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Focus cleared on purpose has an owner that gives it back, as a
        // dialog does once it has closed. An open one keeps its own.
        if window.focused(cx).is_none() || window.has_active_dialog(cx) {
            return;
        }
        if self.state.read(cx).shows_search() {
            self.focus_pane(Pane::Stage, window, cx);
        } else if self.presenting || self.explorer_hidden {
            window.focus(&self.stage.focus_handle(cx), cx);
        } else {
            window.focus(&self.explorer.focus_handle(cx), cx);
        }
        // GPUI does not redraw for focus moved while it draws.
        window.defer(cx, |window, _| window.refresh());
    }

    /// The pane holding keyboard focus, if any.
    fn focused_pane(&self, window: &Window, cx: &App) -> Option<Pane> {
        match self.explorer.read(cx).focused(window, cx) {
            Some(ExplorerFocus::Filter) => Some(Pane::Filter),
            Some(ExplorerFocus::Tree) => Some(Pane::Tree),
            None if self.stage.read(cx).contains_focused(window, cx) => Some(Pane::Stage),
            None => None,
        }
    }

    /// Tab and shift-Tab: filter, tree, stage, round again. The filter is
    /// skipped while no folder is open, and the explorer while it is hidden.
    fn cycle_pane(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let order: &[Pane] = if self.explorer_hidden {
            &[Pane::Stage]
        } else if self.explorer.read(cx).filter_on_screen(cx) {
            &[Pane::Filter, Pane::Tree, Pane::Stage]
        } else {
            &[Pane::Tree, Pane::Stage]
        };
        let here = self
            .focused_pane(window, cx)
            .and_then(|pane| order.iter().position(|&each| each == pane));
        let next = match (here, forward) {
            (Some(ix), true) => (ix + 1) % order.len(),
            (Some(ix), false) => (ix + order.len() - 1) % order.len(),
            (None, true) => 0,
            (None, false) => order.len() - 1,
        };
        self.focus_pane(order[next], window, cx);
    }

    fn toggle_related(&mut self, _: &ToggleRelated, _: &mut Window, cx: &mut Context<Self>) {
        self.state.update(cx, AppState::toggle_related);
    }

    fn toggle_inspector(&mut self, _: &ToggleInspector, _: &mut Window, cx: &mut Context<Self>) {
        self.state.update(cx, AppState::toggle_inspector);
    }

    fn toggle_welcome_tips(
        &mut self,
        _: &ToggleWelcomeTips,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.update(cx, AppState::toggle_welcome_tips);
    }

    fn view_actions(&self, cx: &Context<Self>) -> gpui_kit::Div {
        let can_follow = self.state.read(cx).can_follow_folder();
        let root = v_flex()
            .size_full()
            .on_action(cx.listener(Self::toggle_welcome_tips))
            .when(self.state.read(cx).staged_check().is_some(), |root| {
                root.on_action(cx.listener(Self::select_file))
            })
            .when(can_follow, |root| {
                root.on_action(cx.listener(Self::toggle_follow_folder))
            });
        if self.state.read(cx).stage_view() != crate::StageView::Folder {
            return root;
        }
        root.on_action(cx.listener(|this, _: &FolderGalleryView, _, cx| {
            this.state
                .update(cx, |s, cx| s.set_folder_layout(FolderLayout::Gallery, cx));
        }))
        .on_action(cx.listener(|this, _: &FolderListView, _, cx| {
            this.state
                .update(cx, |s, cx| s.set_folder_layout(FolderLayout::List, cx));
        }))
        .on_action(cx.listener(|this, _: &FolderStorageView, _, cx| {
            this.state
                .update(cx, |s, cx| s.set_folder_layout(FolderLayout::Storage, cx));
        }))
        .on_action(cx.listener(|this, _: &FolderAtlasView, _, cx| {
            this.state
                .update(cx, |s, cx| s.set_folder_layout(FolderLayout::Atlas, cx));
        }))
    }

    fn focus_pane(&mut self, pane: Pane, window: &mut Window, cx: &mut Context<Self>) {
        match pane {
            Pane::Filter => self
                .explorer
                .update(cx, |explorer, cx| explorer.focus_filter(window, cx)),
            Pane::Tree => self
                .explorer
                .update(cx, |explorer, cx| explorer.focus_tree(window, cx)),
            Pane::Stage => {
                if !self.state.read(cx).shows_search() {
                    window.focus(&self.stage.focus_handle(cx), cx);
                }
                self.stage
                    .update(cx, |stage, cx| stage.focused_by_key(window, cx));
            }
        }
    }
    fn bind_workspace_actions(root: gpui_kit::Div, cx: &Context<Self>) -> gpui_kit::Div {
        root.on_action(cx.listener(Self::focus_filter))
            .on_action(cx.listener(Self::focus_sidebar_filter))
            .on_action(cx.listener(Self::find_in_file))
            .on_action(cx.listener(Self::open_search))
            .on_action(cx.listener(|this, _: &OpenCommandPalette, window, cx| {
                this.open_command_palette(
                    crate::commands::palette::PaletteMode::Commands,
                    None,
                    window,
                    cx,
                );
            }))
            .on_action(cx.listener(|this, _: &OpenQuickOpen, window, cx| {
                this.open_command_palette(
                    crate::commands::palette::PaletteMode::QuickOpen,
                    None,
                    window,
                    cx,
                );
            }))
            .on_action(cx.listener(|this, _: &OpenKeyboardShortcuts, window, cx| {
                this.open_shortcuts_manager(window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenMcpControlCenter, window, cx| {
                this.open_mcp_control_center(window, cx);
            }))
            .on_action(cx.listener(Self::manage_search))
            .on_action(cx.listener(Self::add_folder_picker))
            .on_action(cx.listener(Self::expand_all))
            .on_action(cx.listener(Self::collapse_all))
            .on_action(cx.listener(Self::select_all_files))
            .on_action(cx.listener(Self::deselect_all))
            .on_action(cx.listener(Self::toggle_sidebar))
            .on_action(cx.listener(Self::toggle_related))
            .on_action(cx.listener(Self::toggle_inspector))
            .on_action(cx.listener(Self::compare_selected))
            .on_action(cx.listener(Self::go_back))
            .on_action(cx.listener(Self::go_forward))
            .map(|el| Self::bind_file_op_actions(el, cx))
    }

    fn render_panes(&self) -> gpui_kit::Div {
        if self.explorer_hidden {
            // The stage alone below the bar, as the presentation lays it
            // out; the split is not drawn and keeps the explorer's width.
            return div().flex_1().min_h_0().child(
                div()
                    .id("stage-pane")
                    .test_support()
                    .size_full()
                    .child(self.stage.clone().cached(pane())),
            );
        }
        div().flex_1().min_h_0().child(
            h_resizable("panes")
                .with_state(&self.split)
                .child(
                    resizable_panel()
                        .size(self.explorer_width)
                        .size_range(px(EXPLORER_MIN_WIDTH)..Pixels::MAX)
                        // A window resize changes the stage's width, not
                        // the explorer's.
                        .fixed()
                        .child(
                            div()
                                .id("explorer-pane")
                                .test_support()
                                .size_full()
                                .child(self.explorer.clone().cached(pane())),
                        ),
                )
                .child(
                    resizable_panel()
                        .size_range(px(STAGE_MIN_WIDTH)..Pixels::MAX)
                        .child(
                            div()
                                .id("stage-pane")
                                .test_support()
                                .size_full()
                                .child(self.stage.clone().cached(pane())),
                        ),
                ),
        )
    }
}

/// The explorer's width in a window `window` pixels wide: at least its
/// minimum, and otherwise narrow enough to leave the stage its own.
fn fit_explorer(width: f32, window: f32) -> f32 {
    width.min(window - STAGE_MIN_WIDTH).max(EXPLORER_MIN_WIDTH)
}

/// The layout of a cached pane: it fills its side of the split. A cached
/// view is laid out from this style instead of being measured.
fn pane() -> StyleRefinement {
    StyleRefinement::default().size_full()
}

impl Render for AppView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.external_drag.is_some() && (self.presenting || !cx.has_active_drag()) {
            self.external_drag = None;
            self.explorer.update(cx, ExplorerPanel::clear_external_drop);
        }
        let root = self
            .view_actions(cx)
            .relative()
            .on_action(cx.listener(Self::next_pane))
            .on_action(cx.listener(Self::previous_pane))
            .on_action(cx.listener(|this, _: &ZoomIn, _, cx| {
                this.stage.update(cx, Stage::zoom_in);
            }))
            .on_action(cx.listener(|this, _: &ZoomOut, _, cx| {
                this.stage.update(cx, Stage::zoom_out);
            }))
            .on_action(cx.listener(|this, _: &ZoomReset, _, cx| {
                this.stage.update(cx, Stage::zoom_reset);
            }))
            .on_action(cx.listener(Self::focus_explorer))
            .on_action(cx.listener(Self::start_presenting))
            .on_action(cx.listener(Self::toggle_show_ignored))
            .on_action(cx.listener(Self::refresh))
            .on_action(cx.listener(Self::reveal))
            .on_action(cx.listener(Self::copy_path))
            .on_action(|_: &AppearanceSystem, window, cx| {
                theme::set_appearance(Appearance::System, window, cx);
            })
            .on_action(|_: &AppearanceLight, window, cx| {
                theme::set_appearance(Appearance::Light, window, cx);
            })
            .on_action(|_: &AppearanceDark, window, cx| {
                theme::set_appearance(Appearance::Dark, window, cx);
            })
            .on_action(|_: &Minimize, window, _| window.minimize_window())
            .on_action(|_: &Zoom, window, _| window.zoom_window())
            .on_action(|_: &ToggleFullScreen, window, _| window.toggle_fullscreen())
            // Closing the window quits, as its close button does.
            .on_action(cx.listener(Self::close_window))
            // With no updater the menu bar shows these disabled.
            .when(self.updater.is_some(), |root| {
                root.on_action(cx.listener(Self::check_for_updates))
                    .on_action(cx.listener(Self::toggle_check_automatically))
                    .on_action(cx.listener(Self::show_update))
                    .on_action(cx.listener(Self::install_update))
            });
        if self.presenting {
            // The commands below act on what a presentation hides: no key
            // reaches them, and their menu items show disabled.
            return root.child(self.stage.clone().cached(pane()));
        }
        let bar = title_bar::window_bar(
            &self.state,
            (!self.explorer_hidden).then(|| px(self.explorer_width(cx))),
            Appearance::current(cx),
            self.updater.as_ref().map(|updater| updater.read(cx)),
            self.mcp.mode(),
            window,
            cx,
        );
        let panes = self.render_panes();
        // Folders and files dropped on the window open as those dropped on
        // the Dock icon do, even after a key press (`STR-56`) or over the
        // selection bar (`STR-61`).
        let drop_overlay = self.render_drop_overlay(cx);
        let root = root
            .on_drag_move::<ExternalPaths>(cx.listener(Self::external_drag_move))
            .on_file_drop_exit(cx.listener(Self::external_drag_exit))
            .capture_any_mouse_up(cx.listener(Self::external_drag_drop))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::external_drag_drop))
            .on_drop(cx.listener(|this, dropped: &ExternalPaths, _, cx| {
                this.external_drag = None;
                this.explorer.update(cx, ExplorerPanel::clear_external_drop);
                this.open_paths(dropped.paths().to_vec(), cx);
            }));
        Self::bind_workspace_actions(root, cx)
            // The mouse's back and forward buttons, anywhere over the window.
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Back),
                cx.listener(|this, _, _, cx| this.state.update(cx, AppState::go_back)),
            )
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Forward),
                cx.listener(|this, _, _, cx| this.state.update(cx, AppState::go_forward)),
            )
            // A press on the bar hides the tree's focus ring, as one in the
            // explorer does: the bar holds the explorer's commands.
            .child(
                div()
                    .flex_shrink_0()
                    .capture_any_mouse_down(cx.listener(|this, _, _, cx| {
                        this.explorer.update(cx, ExplorerPanel::pointer_down);
                    }))
                    .child(bar),
            )
            .child(panes)
            .children(drop_overlay)
    }
}

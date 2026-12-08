//! Full-width hybrid search view rendered on the Stage (`⌘K` / `Ctrl+K` or
//! Title Bar search entry).
//!
//! Runs two-phase progressive retrieval:
//! 1. Phase 1 (filename/path + SQLite FTS5 fused with RRF) runs immediately
//!    with zero ML weights required.
//! 2. Phase 2 (semantic embeddings across all open roots in scope) runs on a
//!    persistent background worker whenever the local model is installed and
//!    merges into the same RRF ranking.

mod render;

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};

use explorer::{KindFilter, NodeId};
use futures::StreamExt as _;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable, KeyDownEvent,
    Result, ScrollStrategy, Subscription, SvgRenderer, Task, UniformListScrollHandle, Window,
};

use crate::audio::AudioEngine;
use crate::explorer_panel::{IndexEvent, ModelDownloadState, WorkerDone};
use crate::keys::{
    CancelFilter, FocusFirstTile, FocusLastTile, FocusNextTile, FocusPreviousTile, FocusTileAbove,
    FocusTileBelow, FocusTilePageDown, FocusTilePageUp, OpenTile, Present,
};
use crate::search::{self, Hit, HybridRequest, ModelProfile, Order, Query, Results, SearchScope};
use crate::stage::gallery::disk_cache::DiskCache;
use crate::stage::gallery::grid::Grid;
use crate::stage::gallery::read::{self as thumb_read, Read as ThumbRead};
use crate::stage::gallery::thumbs::{Reading, THUMBNAIL_BYTES, Thumbs};
use crate::state::{AppState, TileMotion, tile_after};

/// Maximum concurrent thumbnail reads for search cards/rows.
const LOADS: usize = 4;

/// How search results are presented on the Stage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SearchLayout {
    #[default]
    Grid,
    List,
}

/// Actions emitted by [`StageSearch`] up to [`crate::AppView`].
pub(crate) enum StageSearchEvent {
    DownloadModel,
    DownloadAudio,
    CancelDownload,
}

struct ThumbLoad {
    _task: Task<Result<()>>,
    stop: Arc<AtomicBool>,
}

struct ThumbWant {
    path: Arc<Path>,
    name: gpui_kit::SharedString,
    held: Option<crate::stage::load::Stamp>,
    fit: (u32, u32),
    tree: u64,
}

struct SearchJob {
    stop: Arc<AtomicBool>,
    done: Arc<WorkerDone>,
    commands: mpsc::Sender<search::library::Read>,
    roots: Vec<PathBuf>,
    scope: SearchScope,
    tree_generation: u64,
}

impl Drop for SearchJob {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

struct DoneGuard(Arc<WorkerDone>);

impl Drop for DoneGuard {
    fn drop(&mut self) {
        self.0.mark_done();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BannerState {
    Installed,
    Missing,
    Dismissed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ActiveDownload {
    for_audio: bool,
    state: ModelDownloadState,
}

struct ModelBanner {
    core: BannerState,
    audio: BannerState,
    download: Option<ActiveDownload>,
}

/// Full-width Stage Search entity owned by [`crate::stage::Stage`].
pub(crate) struct StageSearch {
    state: Entity<AppState>,
    store: Option<PathBuf>,
    profile: ModelProfile,
    audio_engine: AudioEngine,
    audition_task: Option<Task<()>>,
    focus_handle: FocusHandle,
    input: Entity<InputState>,
    scope: SearchScope,
    /// Most recently browsed subfolder before entering Search, offered as a
    /// quick scope option alongside `All Folders` and each open root.
    browsed_folder: Option<PathBuf>,
    kind: KindFilter,
    order: Order,
    layout: SearchLayout,
    scroll: UniformListScrollHandle,
    grid: Option<Grid>,
    drawn: Range<usize>,
    thumbs: Thumbs,
    disk_cache: Option<Arc<DiskCache>>,
    loading: HashMap<Arc<Path>, ThumbLoad>,
    pump_queued: bool,
    svg: SvgRenderer,
    banner: ModelBanner,
    results: Results,
    visible: Vec<Hit>,
    selected: Option<usize>,
    ring: bool,
    hovered: Option<usize>,
    /// Active hover-scrubbing `(card_index, frame_index)` for video search cards.
    scrub: Option<(usize, usize)>,
    error: Option<String>,
    job: Option<SearchJob>,
    stopping_workers: Vec<Arc<WorkerDone>>,
    phase1_task: Option<Task<()>>,
    phase1_cancel: Arc<AtomicBool>,
    memory_fts: Arc<Mutex<search::fts::MemoryFts>>,
    workspace_dirty: bool,
    search_generation: u64,
    last_tree_generation: u64,
    last_roots: Vec<PathBuf>,
    _subscriptions: [Subscription; 2],
}

impl EventEmitter<StageSearchEvent> for StageSearch {}

impl Focusable for StageSearch {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl std::fmt::Debug for StageSearch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StageSearch")
            .field("scope", &self.scope)
            .field("kind", &self.kind)
            .field("layout", &self.layout)
            .field("visible", &self.visible.len())
            .finish_non_exhaustive()
    }
}

impl StageSearch {
    pub(crate) fn new(
        state: Entity<AppState>,
        session: &crate::Session,
        disk_cache: Option<Arc<DiskCache>>,
        audio_engine: AudioEngine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let store = session.search_dir.clone();
        let profile = search::resolve_profile(store.as_deref(), session.model_profile);
        let model_installed = store
            .as_deref()
            .is_some_and(|dir| search::installed(dir, profile));
        let audio_installed = store.as_deref().is_some_and(search::audio_installed);
        let input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Search files and contents"));
        let subscriptions =
            [
                cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| {
                    match event {
                        InputEvent::Change => this.run_search(cx),
                        InputEvent::PressEnter { .. } => this.submit_from_input(window, cx),
                        _ => {}
                    }
                }),
                cx.observe(&state, |this, _, cx| {
                    this.state_changed(cx);
                }),
            ];
        cx.on_release(|this, cx| {
            for image in this.thumbs.drain() {
                cx.drop_image(image, None);
            }
        })
        .detach();
        let (last_tree_generation, last_roots) = {
            let model = state.read(cx);
            (model.staged().0, model.root_folders())
        };
        Self {
            state,
            store,
            profile,
            audio_engine,
            audition_task: None,
            focus_handle: cx.focus_handle(),
            input,
            scope: SearchScope::AllFolders,
            browsed_folder: None,
            kind: KindFilter::All,
            order: Order::Relevance,
            layout: SearchLayout::Grid,
            scroll: UniformListScrollHandle::new(),
            grid: None,
            drawn: 0..0,
            thumbs: Thumbs::with_budget(THUMBNAIL_BYTES),
            disk_cache,
            loading: HashMap::new(),
            pump_queued: false,
            svg: cx.svg_renderer(),
            banner: ModelBanner {
                core: if model_installed {
                    BannerState::Installed
                } else {
                    BannerState::Missing
                },
                audio: if audio_installed {
                    BannerState::Installed
                } else {
                    BannerState::Missing
                },
                download: None,
            },
            results: Results::default(),
            visible: Vec::new(),
            selected: None,
            ring: false,
            hovered: None,
            scrub: None,
            error: None,
            job: None,
            stopping_workers: Vec::new(),
            phase1_task: None,
            phase1_cancel: Arc::new(AtomicBool::new(false)),
            memory_fts: Arc::new(Mutex::new(search::fts::MemoryFts::new())),
            workspace_dirty: false,
            search_generation: 0,
            last_tree_generation,
            last_roots,
            _subscriptions: subscriptions,
        }
    }

    pub(crate) fn contains_focused(&self, window: &Window, cx: &App) -> bool {
        self.focus_handle.contains_focused(window, cx)
            || self.input.focus_handle(cx).contains_focused(window, cx)
    }

    /// Focuses the Stage Search query input with its text selected and captures
    /// any browsed subfolder for the Scope dropdown.
    pub(crate) fn focus_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.capture_browsed_folder(cx);
        self.input.update(cx, |input, cx| {
            input.focus(window, cx);
            input.select_all(window, cx);
        });
        let stale = std::mem::take(&mut self.workspace_dirty);
        if stale
            || (!self.query_text(cx).is_empty() && self.job.is_none() && self.phase1_task.is_none())
        {
            self.run_search(cx);
        }
        cx.notify();
    }

    /// Stops background thumbnail reads and any inline hover audition when
    /// leaving Stage Search while keeping the query, results, and scroll warm.
    pub(crate) fn on_hidden(&mut self) {
        self.stop_thumbs();
        self.audition_task = None;
    }

    pub(super) fn toggle_audition(
        &mut self,
        path: Arc<Path>,
        start_ms: u64,
        cx: &mut Context<Self>,
    ) {
        if self.audio_engine.is_playing_path(&path) {
            self.audio_engine.stop();
            self.audition_task = None;
            cx.notify();
            return;
        }
        let engine = self.audio_engine.clone();
        let decode_path = Arc::clone(&path);
        self.audition_task = Some(cx.spawn(async move |this, cx| {
            let decoded = cx
                .background_spawn(async move { crate::audio::decode_audio(&decode_path, 48).ok() })
                .await;
            if let Some(decoded) = decoded {
                engine.load(path, &decoded, start_ms, true);
                let _alive = this.update(cx, |_, cx| cx.notify());
            }
        }));
        cx.notify();
    }

    /// Handles indexing and model lifecycle events forwarded from [`crate::explorer_panel::ExplorerPanel`].
    pub(crate) fn handle_index_event(&mut self, event: &IndexEvent, cx: &mut Context<Self>) {
        match event {
            IndexEvent::Committed(entries) => {
                if let Some(job) = &self.job {
                    let _alive = job
                        .commands
                        .send(search::library::Read::Committed(entries.clone()));
                }
            }
            IndexEvent::Reconciled(delta) => {
                self.memory_fts = Arc::new(Mutex::new(search::fts::MemoryFts::new()));
                if let Some(job) = &self.job {
                    let _alive = job
                        .commands
                        .send(search::library::Read::Reconciled(delta.clone()));
                } else if self.state.read(cx).shows_search() {
                    if !self.query_text(cx).is_empty() {
                        self.run_search(cx);
                    }
                } else {
                    self.workspace_dirty = true;
                }
            }
            IndexEvent::StopSearch(barrier) => {
                self.phase1_cancel.store(true, Ordering::Relaxed);
                self.phase1_task = None;
                self.search_generation += 1;
                self.stop_job();
                self.memory_fts = Arc::new(Mutex::new(search::fts::MemoryFts::new()));
                for done in &self.stopping_workers {
                    barrier.register(Arc::clone(done));
                }
                self.workspace_dirty = true;
                cx.notify();
            }
            IndexEvent::ModelState {
                profile,
                installed,
                audio_installed,
                downloading_audio,
                downloading,
            } => {
                let profile_changed = self.profile != *profile;
                let was_installed = self.banner.core == BannerState::Installed;
                let was_audio = self.banner.audio == BannerState::Installed;
                let became_installed = !was_installed && *installed;
                let removed = was_installed && !*installed;
                let audio_changed = was_audio != *audio_installed;
                self.profile = *profile;
                self.banner.core = if *installed {
                    BannerState::Installed
                } else if profile_changed || was_installed {
                    BannerState::Missing
                } else {
                    self.banner.core
                };
                self.banner.audio = if *audio_installed {
                    BannerState::Installed
                } else if profile_changed || was_audio {
                    BannerState::Missing
                } else {
                    self.banner.audio
                };
                self.banner.download = downloading.as_ref().map(|state| ActiveDownload {
                    for_audio: *downloading_audio,
                    state: state.clone(),
                });
                if profile_changed {
                    self.memory_fts = Arc::new(Mutex::new(search::fts::MemoryFts::new()));
                }
                if profile_changed || became_installed || removed || audio_changed {
                    self.stop_job();
                    if self.state.read(cx).shows_search() && !self.query_text(cx).is_empty() {
                        self.run_search(cx);
                    } else {
                        self.workspace_dirty = true;
                    }
                }
                cx.notify();
            }
        }
    }

    /// Cancels and drops any active hybrid search worker, keeping its completion
    /// handle until the OS thread exits so destructive removal waits for it.
    fn stop_job(&mut self) {
        self.stopping_workers.retain(|done| !done.is_done());
        if let Some(job) = self.job.take() {
            let done = Arc::clone(&job.done);
            drop(job);
            if !done.is_done() {
                self.stopping_workers.push(done);
            }
        }
    }

    fn state_changed(&mut self, cx: &mut Context<Self>) {
        let (generation, roots, shows_search) = {
            let state = self.state.read(cx);
            (state.staged().0, state.root_folders(), state.shows_search())
        };
        let workspace_changed = generation != self.last_tree_generation || roots != self.last_roots;
        self.last_tree_generation = generation;
        self.last_roots = roots;

        if workspace_changed {
            self.phase1_cancel.store(true, Ordering::Relaxed);
            self.phase1_task = None;
            self.stop_job();
            self.memory_fts = Arc::new(Mutex::new(search::fts::MemoryFts::new()));
            self.reconcile_scope(&self.last_roots.clone());
        }

        if !shows_search {
            if workspace_changed {
                self.workspace_dirty = true;
            }
            self.capture_browsed_folder(cx);
            return;
        }
        if workspace_changed || std::mem::take(&mut self.workspace_dirty) {
            if self.query_text(cx).is_empty() {
                self.results = Results::default();
                self.visible.clear();
                self.selected = None;
                cx.notify();
            } else {
                self.run_search(cx);
            }
        } else {
            // Selection state (checkboxes) may have changed; redraw cards/rows.
            cx.notify();
        }
    }

    fn capture_browsed_folder(&mut self, cx: &App) {
        self.capture_browsed_folder_from(self.state.read(cx));
    }

    fn capture_browsed_folder_from(&mut self, state: &AppState) {
        let Some((explorer, id)) = state.explorer().zip(state.current()) else {
            return;
        };
        let tree = explorer.tree();
        let folder_id = if tree.kind(id).is_folder() {
            Some(id)
        } else {
            tree.parent(id).filter(|&p| p != NodeId::ROOT)
        };
        if let Some(dir_id) = folder_id {
            let path = tree.abs_path(dir_id);
            if path.is_absolute() {
                self.browsed_folder = Some(path);
            }
        }
    }

    fn reconcile_scope(&mut self, roots: &[PathBuf]) {
        if let SearchScope::Folder(dir) = &self.scope
            && !roots
                .iter()
                .any(|root| dir.starts_with(root) || root.starts_with(dir))
        {
            self.scope = SearchScope::AllFolders;
        }
        if let Some(dir) = &self.browsed_folder
            && !roots.iter().any(|root| dir.starts_with(root))
        {
            self.browsed_folder = None;
        }
    }

    fn query_text(&self, cx: &App) -> String {
        self.input.read(cx).value().trim().to_owned()
    }

    fn run_search(&mut self, cx: &mut Context<Self>) {
        let text = self.query_text(cx);
        self.error = None;
        if text.is_empty() {
            self.search_generation += 1;
            self.stop_job();
            self.phase1_task = None;
            self.results = Results::default();
            self.visible.clear();
            self.selected = None;
            self.hovered = None;
            self.scrub = None;
            self.stop_thumbs();
            cx.notify();
            return;
        }

        let (roots, tree, tree_generation) = {
            let state = self.state.read(cx);
            (
                state.root_folders(),
                state.explorer().map(|e| Arc::clone(e.tree())),
                state.staged().0,
            )
        };
        self.reconcile_scope(&roots);
        let query = Query {
            text,
            kind: self.kind,
        };

        if self.banner.core != BannerState::Installed {
            self.run_phase1_only(roots, tree, query, cx);
            return;
        }

        self.phase1_task = None;
        if let Some(job) = &self.job
            && job.roots == roots
            && job.scope == self.scope
            && job.tree_generation == tree_generation
            && job
                .commands
                .send(search::library::Read::Query(query.clone()))
                .is_ok()
        {
            self.results.semantic_pending = true;
            cx.notify();
            return;
        }

        self.spawn_hybrid_worker(roots, tree, tree_generation, query, cx);
    }

    /// Runs Phase 1 (in-memory filename/path + SQLite FTS5) on GPUI's background
    /// executor so searches without a downloaded model are instant, non-blocking,
    /// deterministic in tests, and write zero files to search storage.
    fn run_phase1_only(
        &mut self,
        roots: Vec<PathBuf>,
        tree: Option<Arc<explorer::Tree>>,
        query: Query,
        cx: &mut Context<Self>,
    ) {
        self.stop_job();
        self.phase1_cancel.store(true, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        self.phase1_cancel = Arc::clone(&cancel);
        self.search_generation += 1;
        let generation = self.search_generation;
        let store = self.store.clone();
        let profile = self.profile;
        let scope = self.scope.clone();
        let memory_fts = Arc::clone(&self.memory_fts);
        self.phase1_task = Some(cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_spawn(async move {
                    let mut guard = memory_fts.lock().unwrap_or_else(PoisonError::into_inner);
                    search::hybrid::phase1_lexical_live(
                        store.as_deref(),
                        profile,
                        &roots,
                        &scope,
                        tree.as_deref(),
                        &query,
                        &mut guard,
                        &cancel,
                    )
                    .map(|(_, _, hits)| Results {
                        query,
                        hits,
                        complete: true,
                        semantic_pending: false,
                        ..Results::default()
                    })
                    .map_err(|e| format!("{e:#}"))
                })
                .await;
            let _alive = this.update(cx, |this, cx| {
                if this.search_generation == generation {
                    this.phase1_task = None;
                    this.apply_outcome(outcome, cx);
                }
            });
        }));
    }

    /// Spawns a persistent hybrid worker thread that publishes Phase 1
    /// immediately and upgrades to full 3-signal RRF once Phase 2 semantic
    /// inference completes, keeping the model & vectors warm across keystrokes.
    fn spawn_hybrid_worker(
        &mut self,
        roots: Vec<PathBuf>,
        tree: Option<Arc<explorer::Tree>>,
        tree_generation: u64,
        query: Query,
        cx: &mut Context<Self>,
    ) {
        self.stop_job();
        self.search_generation += 1;
        let generation = self.search_generation;
        let stop = Arc::new(AtomicBool::new(false));
        let cancel = Arc::clone(&stop);
        let done = Arc::new(WorkerDone::default());
        let done_signal = Arc::clone(&done);
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (tx, mut rx) = futures::channel::mpsc::unbounded();
        let updates = tx.clone();
        let request = HybridRequest {
            store: self.store.clone(),
            profile: self.profile,
            roots: roots.clone(),
            scope: self.scope.clone(),
            tree,
            query,
        };
        let spawned = std::thread::Builder::new()
            .name("hybrid-search".into())
            .spawn(move || {
                let _guard = DoneGuard(done_signal);
                let outcome = search::library::search(request, &cancel, &cmd_rx, |results| {
                    let _alive = updates.unbounded_send(Ok(Some(results)));
                });
                let _done = tx.unbounded_send(outcome.map(|()| None).map_err(|e| format!("{e:#}")));
            });
        if let Err(error) = spawned {
            self.error = Some(error.to_string());
            cx.notify();
            return;
        }
        self.job = Some(SearchJob {
            stop,
            done,
            commands: cmd_tx,
            roots,
            scope: self.scope.clone(),
            tree_generation,
        });
        self.results.semantic_pending = true;
        cx.notify();

        cx.spawn(async move |this, cx| {
            loop {
                let msg = rx
                    .next()
                    .await
                    .unwrap_or_else(|| Err("Search worker stopped unexpectedly".into()));
                let finished = !matches!(&msg, Ok(Some(_)));
                let alive = this.update(cx, |this, cx| {
                    if this.search_generation != generation {
                        return;
                    }
                    match msg {
                        Ok(Some(results)) => this.apply_outcome(Ok(results), cx),
                        Ok(None) => this.job = None,
                        Err(err) => {
                            this.job = None;
                            this.apply_outcome(Err(err), cx);
                        }
                    }
                });
                if alive.is_err() || finished {
                    break;
                }
            }
        })
        .detach();
    }

    fn apply_outcome(
        &mut self,
        outcome: std::result::Result<Results, String>,
        cx: &mut Context<Self>,
    ) {
        match outcome {
            Ok(results) => {
                let previously_selected = self
                    .selected
                    .and_then(|ix| self.visible.get(ix))
                    .map(|hit| hit.path.clone());
                self.error = None;
                self.visible = self.order.sorted(&results.hits);
                self.results = results;
                self.selected = previously_selected
                    .and_then(|path| self.visible.iter().position(|h| h.path == path))
                    .or_else(|| (!self.visible.is_empty()).then_some(0));
            }
            Err(error) => {
                if error != "Paused" {
                    self.error = Some(error);
                }
                self.results.semantic_pending = false;
                self.results.complete = true;
            }
        }
        cx.notify();
    }

    fn set_scope(&mut self, scope: SearchScope, cx: &mut Context<Self>) {
        if self.scope != scope {
            self.scope = scope;
            self.scroll = UniformListScrollHandle::new();
            self.run_search(cx);
            cx.notify();
        }
    }

    fn set_kind(&mut self, kind: KindFilter, cx: &mut Context<Self>) {
        if self.kind != kind {
            self.kind = kind;
            self.scroll = UniformListScrollHandle::new();
            self.run_search(cx);
            cx.notify();
        }
    }

    fn set_order(&mut self, order: Order, cx: &mut Context<Self>) {
        if self.order != order {
            self.order = order;
            let current_path = self
                .selected
                .and_then(|ix| self.visible.get(ix))
                .map(|hit| hit.path.clone());
            self.visible = self.order.sorted(&self.results.hits);
            self.selected = current_path
                .and_then(|path| self.visible.iter().position(|h| h.path == path))
                .or_else(|| (!self.visible.is_empty()).then_some(0));
            self.scroll = UniformListScrollHandle::new();
            cx.notify();
        }
    }

    fn set_layout(&mut self, layout: SearchLayout, cx: &mut Context<Self>) {
        if self.layout != layout {
            self.layout = layout;
            self.grid = None;
            self.drawn = 0..0;
            self.scroll = UniformListScrollHandle::new();
            cx.notify();
        }
    }

    fn open_hit(&mut self, index: usize, present: bool, cx: &mut Context<Self>) {
        let Some(hit) = self.visible.get(index) else {
            return;
        };
        let path = hit.path.clone();
        let snippet = hit.snippet.clone();
        let timestamp_ms = hit.span.map(|s| s.start_ms);
        self.selected = Some(index);
        self.state.update(cx, |state, cx| {
            state.open_search_hit(&path, snippet, timestamp_ms, present, cx);
        });
    }

    fn submit_from_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let query = self.query_text(cx);
        if query.is_empty() {
            return;
        }
        if self.results.query.text == query && !self.visible.is_empty() {
            let ix = self.selected.unwrap_or(0).min(self.visible.len() - 1);
            self.open_hit(ix, false, cx);
        } else {
            self.run_search(cx);
            if !self.visible.is_empty() {
                self.focus_results(window, cx);
            }
        }
    }

    fn input_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.keystroke.key == "down"
            && !event.keystroke.modifiers.modified()
            && !self.visible.is_empty()
        {
            cx.stop_propagation();
            self.focus_results(window, cx);
        }
    }

    fn focus_results(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.visible.is_empty() {
            return;
        }
        let ix = self.selected.unwrap_or(0).min(self.visible.len() - 1);
        self.selected = Some(ix);
        self.ring = true;
        window.focus(&self.focus_handle, cx);
        if let Some(grid) = self.grid {
            self.scroll
                .scroll_to_item(grid.row_of(ix), ScrollStrategy::Nearest);
        }
        cx.notify();
    }

    fn cancel_input(&mut self, _: &CancelFilter, window: &mut Window, cx: &mut Context<Self>) {
        if self.input.read(cx).value().is_empty() {
            self.state.update(cx, AppState::close_search);
        } else {
            self.input
                .update(cx, |input, cx| input.set_value("", window, cx));
            self.run_search(cx);
        }
    }

    fn cancel_results(&mut self, _: &CancelFilter, window: &mut Window, cx: &mut Context<Self>) {
        self.ring = false;
        self.focus_input(window, cx);
    }

    fn move_selection(&mut self, motion: TileMotion, cx: &mut Context<Self>) {
        if self.visible.is_empty() {
            return;
        }
        let columns = self.grid.map_or(1, |g| g.columns);
        let motion = match (motion, self.grid) {
            (TileMotion::PageUp(_), Some(g)) => TileMotion::PageUp(g.page()),
            (TileMotion::PageDown(_), Some(g)) => TileMotion::PageDown(g.page()),
            (other, _) => other,
        };
        let from = self.selected.unwrap_or(0).min(self.visible.len() - 1);
        let to = tile_after(motion, from, self.visible.len(), columns);
        self.selected = Some(to);
        self.ring = true;
        if let Some(grid) = self.grid {
            self.scroll
                .scroll_to_item(grid.row_of(to), ScrollStrategy::Nearest);
        }
        cx.notify();
    }

    fn open_selected(&mut self, _: &OpenTile, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(ix) = self.selected {
            self.open_hit(ix, false, cx);
        }
    }

    fn present_selected(&mut self, _: &Present, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(ix) = self.selected {
            self.open_hit(ix, true, cx);
        }
    }

    fn focus_previous(&mut self, _: &FocusPreviousTile, _: &mut Window, cx: &mut Context<Self>) {
        self.move_selection(TileMotion::Previous, cx);
    }

    fn focus_next(&mut self, _: &FocusNextTile, _: &mut Window, cx: &mut Context<Self>) {
        self.move_selection(TileMotion::Next, cx);
    }

    fn focus_above(&mut self, _: &FocusTileAbove, _: &mut Window, cx: &mut Context<Self>) {
        self.move_selection(TileMotion::Up, cx);
    }

    fn focus_below(&mut self, _: &FocusTileBelow, _: &mut Window, cx: &mut Context<Self>) {
        self.move_selection(TileMotion::Down, cx);
    }

    fn focus_first(&mut self, _: &FocusFirstTile, _: &mut Window, cx: &mut Context<Self>) {
        self.move_selection(TileMotion::First, cx);
    }

    fn focus_last(&mut self, _: &FocusLastTile, _: &mut Window, cx: &mut Context<Self>) {
        self.move_selection(TileMotion::Last, cx);
    }

    fn focus_page_up(&mut self, _: &FocusTilePageUp, _: &mut Window, cx: &mut Context<Self>) {
        self.move_selection(TileMotion::PageUp(1), cx);
    }

    fn focus_page_down(&mut self, _: &FocusTilePageDown, _: &mut Window, cx: &mut Context<Self>) {
        self.move_selection(TileMotion::PageDown(1), cx);
    }

    fn set_hover(&mut self, index: usize, hovered: bool, cx: &mut Context<Self>) {
        let next = match (hovered, self.hovered) {
            (true, _) => Some(index),
            (false, Some(was)) if was == index => None,
            (false, was) => was,
        };
        let scrub_cleared = if !hovered && self.scrub.is_some_and(|(ix, _)| ix == index) {
            self.scrub = None;
            true
        } else {
            false
        };
        if next != self.hovered || scrub_cleared {
            self.hovered = next;
            cx.notify();
        }
    }

    pub(super) fn scrub_video(&mut self, index: usize, frame_idx: usize, cx: &mut Context<Self>) {
        if self.scrub != Some((index, frame_idx)) {
            self.scrub = Some((index, frame_idx));
            cx.notify();
        }
    }

    // Thumbnail pumping

    fn stop_thumbs(&self) {
        for load in self.loading.values() {
            load.stop.store(true, Ordering::Relaxed);
        }
    }

    fn queue_pump(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !self.pump_queued {
            self.pump_queued = true;
            cx.defer_in(window, |this, window, cx| {
                this.pump_queued = false;
                this.pump(window, cx);
            });
        }
    }

    fn pump(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let wanted = self.wanted(window, cx);
        let keep: HashSet<&Path> = wanted.iter().map(|w| w.path.as_ref()).collect();
        for (path, load) in &self.loading {
            load.stop
                .store(!keep.contains(path.as_ref()), Ordering::Relaxed);
        }
        for want in wanted {
            if self.loading.len() >= LOADS {
                break;
            }
            if !self.loading.contains_key(&want.path) {
                self.start_thumb(want, window, cx);
            }
        }
    }

    fn wanted(&self, window: &Window, cx: &App) -> Vec<ThumbWant> {
        let state = self.state.read(cx);
        let Some(grid) = self.grid else {
            return Vec::new();
        };
        if !state.shows_search() || self.visible.is_empty() {
            return Vec::new();
        }
        let generation = state.staged().0;
        let fit = match self.layout {
            SearchLayout::Grid => grid.thumbnail_box(),
            SearchLayout::List => {
                let scale = window.scale_factor().max(1.0);
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "list preview dimensions are small positive device pixels"
                )]
                let (w, h) = ((48.0 * scale).ceil() as u32, (36.0 * scale).ceil() as u32);
                (w, h)
            }
        };
        let drawn = self.drawn.start.min(grid.rows)..self.drawn.end.min(grid.rows);
        let below = drawn.end..(drawn.end + 1).min(grid.rows);
        let above = drawn.start.saturating_sub(1)..drawn.start;
        let mut wanted = Vec::new();
        for rows in [drawn, below, above] {
            let start = rows.start * grid.columns;
            let end = (rows.end * grid.columns).min(self.visible.len());
            for hit in self.visible.get(start..end).into_iter().flatten() {
                if self.layout == SearchLayout::List
                    && !hit.is_image()
                    && !hit.is_audio()
                    && !hit.is_video()
                {
                    continue;
                }
                if !hit.path.is_absolute() {
                    continue;
                }
                let path: Arc<Path> = hit.path.as_path().into();
                if let Some(Reading { held }) = self.thumbs.wants(&path, generation, fit) {
                    let name = hit
                        .path
                        .file_name()
                        .unwrap_or(hit.path.as_os_str())
                        .to_string_lossy()
                        .into_owned();
                    wanted.push(ThumbWant {
                        path,
                        name: name.into(),
                        held,
                        fit,
                        tree: generation,
                    });
                }
            }
        }
        wanted
    }

    fn start_thumb(&mut self, want: ThumbWant, window: &mut Window, cx: &mut Context<Self>) {
        let svg = self.svg.clone();
        let disk_cache = self.disk_cache.clone();
        let ThumbWant {
            path,
            name,
            held,
            fit,
            tree,
        } = want;
        let (key, read_path) = (Arc::clone(&path), Arc::clone(&path));
        let stop = Arc::new(AtomicBool::new(false));
        let read_stop = Arc::clone(&stop);
        let task = cx.spawn_in(window, async move |this, cx| {
            let read = cx
                .background_spawn(async move {
                    thumb_read::read(
                        &read_path,
                        &name,
                        held,
                        fit,
                        &svg,
                        disk_cache.as_deref(),
                        &read_stop,
                    )
                })
                .await;
            this.update_in(cx, |this, window, cx| {
                this.thumb_landed(path, read, fit, tree, window, cx);
            })
        });
        self.loading.insert(key, ThumbLoad { _task: task, stop });
    }

    fn thumb_landed(
        &mut self,
        path: Arc<Path>,
        read: ThumbRead,
        fit: (u32, u32),
        tree: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.loading.remove(&path);
        for image in self.thumbs.insert(path, read, fit, tree) {
            cx.drop_image(image, Some(window));
        }
        cx.notify();
    }
}

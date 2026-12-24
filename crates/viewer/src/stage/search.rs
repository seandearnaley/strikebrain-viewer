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
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};

use explorer::{KindFilter, NodeId};
use futures::StreamExt as _;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::{
    App, AppContext as _, ClipboardEntry, Context, Entity, EventEmitter, FocusHandle, Focusable,
    KeyDownEvent, ScrollStrategy, Subscription, SvgRenderer, Task, UniformListScrollHandle, Window,
};

use super::Load;
use crate::audio::AudioEngine;
use crate::explorer_panel::{IndexEvent, ModelDownloadState, WorkerDone};
use crate::keys::{
    CancelFilter, FocusFirstTile, FocusLastTile, FocusNextTile, FocusPreviousTile, FocusTileAbove,
    FocusTileBelow, FocusTilePageDown, FocusTilePageUp, OpenTile, Present,
};
use crate::search::{
    self, Hit, HybridRequest, ModifiedFilter, Order, Query, ResultLimit, Results, SearchMode,
    SearchOptions, SearchScope, SearchSettings, SeedPolarity, SeedTerm, Sensitivity, SizeFilter,
    graph::load_scope_centroids, slab::CentroidItem,
};
use crate::stage::gallery::disk_cache::DiskCache;
use crate::stage::gallery::grid::Grid;
use crate::stage::gallery::read::{self as thumb_read, Read as ThumbRead};
use crate::stage::gallery::thumbs::{Reading, THUMBNAIL_BYTES, Thumbs};
use crate::stage::grouping::{Arrangement, Groups, ResultGrouping};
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

/// Maximum recent searches retained in memory for quick re-entry.
const MAX_RECENT_QUERIES: usize = 6;

/// Maximum concurrent positive/negative semantic seeds in a single Stage Search query.
const MAX_SEEDS: usize = 8;

/// Actions emitted by [`StageSearch`] up to [`crate::AppView`].
pub(crate) enum StageSearchEvent {
    DownloadModel,
    DownloadMedia,
    CancelDownload,
    OpenIndexSettings,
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
    epoch: Arc<AtomicU64>,
    done: Arc<WorkerDone>,
    commands: mpsc::Sender<search::library::Read>,
    query: Query,
    roots: Vec<PathBuf>,
    scope: SearchScope,
    tree_generation: u64,
}

impl SearchJob {
    /// A worker handles multiple queries. Only the most recent one owns the UI.
    fn accepts(&self, results: &Results) -> bool {
        self.query == results.query
    }

    fn request(&mut self, query: &Query, immediate: bool) -> bool {
        self.epoch.fetch_add(1, Ordering::Relaxed);
        if self
            .commands
            .send(search::library::Read::Query {
                query: query.clone(),
                immediate,
            })
            .is_err()
        {
            return false;
        }
        self.query.clone_from(query);
        true
    }

    fn flush(&self) {
        let _alive = self.commands.send(search::library::Read::Flush);
    }

    fn cancel_active(&mut self) {
        self.epoch.fetch_add(1, Ordering::Relaxed);
        self.query = Query::default();
        let _alive = self.commands.send(search::library::Read::Query {
            query: Query::default(),
            immediate: true,
        });
    }
}

impl Drop for SearchJob {
    fn drop(&mut self) {
        self.epoch.fetch_add(1, Ordering::Relaxed);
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
    for_media: bool,
    state: ModelDownloadState,
}

struct ModelBanner {
    core: BannerState,
    media: BannerState,
    download: Option<ActiveDownload>,
}

impl ModelBanner {
    fn initial(store: Option<&Path>, profile: crate::ModelProfile) -> Self {
        let state = |ok| {
            if ok {
                BannerState::Installed
            } else {
                BannerState::Missing
            }
        };
        Self {
            core: state(store.is_some_and(|dir| search::installed(dir, profile))),
            media: state(store.is_some_and(|dir| search::media_installed(dir, profile))),
            download: None,
        }
    }
}

/// Full-width Stage Search entity owned by [`crate::stage::Stage`].
pub(crate) struct StageSearch {
    state: Entity<AppState>,
    store: Option<PathBuf>,
    settings: SearchSettings,
    audio_engine: AudioEngine,
    audition_path: Option<Arc<Path>>,
    audition_task: Option<Task<()>>,
    focus_handle: FocusHandle,
    input: Entity<InputState>,
    /// Active positive (`+`) and negative (`−`) example seeds for cross-modal
    /// "Find Similar" and Rocchio vector-algebra steering (`STR-63`).
    seeds: Vec<SeedTerm>,
    active_concept_id: Option<String>,
    scope: SearchScope,
    /// Most recently browsed subfolder before entering Search, offered as a
    /// quick scope option alongside `All Folders` and each open root.
    browsed_folder: Option<PathBuf>,
    kind: KindFilter,
    options: SearchOptions,
    order: Order,
    layout: SearchLayout,
    groups: Groups,
    centroids: Arc<HashMap<PathBuf, CentroidItem>>,
    centroid_key: Option<(Vec<PathBuf>, crate::ModelProfile, u64)>,
    centroid_index_rev: u64,
    centroid_gen: u64,
    centroid_task: Option<Task<()>>,
    recent_queries: Vec<String>,
    scroll: UniformListScrollHandle,
    grid: Option<Grid>,
    drawn: Range<usize>,
    thumbs: Thumbs,
    disk_cache: Option<Arc<DiskCache>>,
    loading: HashMap<Arc<Path>, Load>,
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
        let settings = SearchSettings {
            profile,
            compute: session.compute_mode,
            media_enabled: session.media_indexing.is_enabled(),
            vision_detail: session.vision_detail,
        };
        let banner = ModelBanner::initial(store.as_deref(), profile);
        let input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Search files and contents"));
        let subscriptions =
            [
                cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| {
                    match event {
                        InputEvent::Change => {
                            if this.active_concept_id.is_some()
                                && !this.input.read(cx).value().trim().is_empty()
                            {
                                this.active_concept_id = None;
                            }
                            this.run_search_with(false, false, cx);
                        }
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
            settings,
            audio_engine,
            audition_path: None,
            audition_task: None,
            focus_handle: cx.focus_handle(),
            input,
            seeds: Vec::new(),
            active_concept_id: None,
            scope: SearchScope::AllFolders,
            browsed_folder: None,
            kind: KindFilter::All,
            options: SearchOptions::default(),
            order: Order::Relevance,
            layout: SearchLayout::Grid,
            groups: Groups::default(),
            centroids: Arc::new(HashMap::new()),
            centroid_key: None,
            centroid_index_rev: 0,
            centroid_gen: 0,
            centroid_task: None,
            recent_queries: Vec::new(),
            scroll: UniformListScrollHandle::new(),
            grid: None,
            drawn: 0..0,
            thumbs: Thumbs::with_budget(THUMBNAIL_BYTES),
            disk_cache,
            loading: HashMap::new(),
            pump_queued: false,
            svg: cx.svg_renderer(),
            banner,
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

    /// The selected result's path: what Reveal and Copy Path act on.
    pub(crate) fn selected_path(&self) -> Option<PathBuf> {
        Some(self.visible.get(self.selected_drawn()?)?.path.clone())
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
        if stale || (self.has_active_query(cx) && self.job.is_none() && self.phase1_task.is_none())
        {
            self.run_search(cx);
        }
        cx.notify();
    }

    /// Starts a cross-modal "Find Similar" / vector-algebra query seeded by
    /// `seeds`, resetting the query box and modality tabs to `All` while keeping
    /// scope intact.
    pub(crate) fn start_find_similar_seeds(
        &mut self,
        seeds: Vec<SeedTerm>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.capture_browsed_folder(cx);
        self.active_concept_id = None;
        self.seeds = seeds;
        self.kind = KindFilter::All;
        self.order = Order::Relevance;
        self.scroll_to_top();
        self.input.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.focus(window, cx);
        });
        self.run_search_with(true, true, cx);
        cx.notify();
    }

    /// Synchronizes active similarity seeds when Back/Forward history jumps
    /// between different `Step::Search` entries.
    pub(crate) fn sync_seeds_from_history(&mut self, seeds: Vec<SeedTerm>, cx: &mut Context<Self>) {
        if self.seeds != seeds {
            self.seeds = seeds;
            self.scroll_to_top();
            self.run_search_with(true, true, cx);
            cx.notify();
        }
    }

    /// Adds a positive (`+`) or negative (`−`) file seed to the active query,
    /// or flips its polarity if already present.
    pub(super) fn steer_file_seed(
        &mut self,
        path: PathBuf,
        polarity: SeedPolarity,
        cx: &mut Context<Self>,
    ) {
        if self.active_concept_id.is_some() {
            self.refine_active_concept(path, polarity, cx);
            return;
        }
        if let Some(existing) = self
            .seeds
            .iter_mut()
            .find(|s| s.target.file_path() == Some(path.as_path()))
        {
            if existing.polarity == polarity {
                return;
            }
            existing.polarity = polarity;
        } else if self.seeds.len() < MAX_SEEDS {
            self.seeds.push(SeedTerm::file(path, polarity));
        } else {
            return;
        }
        self.sync_seeds_and_rerun(cx);
    }

    /// Flips one seed chip between positive (`+`) and negative (`−`).
    pub(super) fn toggle_seed_polarity(&mut self, ix: usize, cx: &mut Context<Self>) {
        if let Some(seed) = self.seeds.get_mut(ix) {
            seed.polarity = seed.polarity.toggle();
            self.sync_seeds_and_rerun(cx);
        }
    }

    /// Removes one seed chip and refreshes results.
    pub(super) fn remove_seed(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix < self.seeds.len() {
            self.seeds.remove(ix);
            self.sync_seeds_and_rerun(cx);
        }
    }

    /// Reads an image or file path(s) from the system clipboard and attaches
    /// them as positive semantic seed chips. Returns `false` when the clipboard
    /// only holds text so normal text paste continues into the search input.
    pub(super) fn paste_clipboard_seed(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(item) = cx.read_from_clipboard() else {
            return false;
        };
        let mut added = false;
        for entry in item.entries() {
            match entry {
                ClipboardEntry::Image(image) => {
                    let bytes = image.bytes();
                    if bytes.is_empty() {
                        continue;
                    }
                    let term = SeedTerm::clipboard_image(bytes.to_vec());
                    if self.push_or_activate_seed(term) {
                        added = true;
                    }
                }
                ClipboardEntry::ExternalPaths(paths) => {
                    for path in paths.paths() {
                        if !path.is_file() {
                            continue;
                        }
                        let resolved = explorer::canonical(path).unwrap_or_else(|_| path.clone());
                        if self.push_or_activate_seed(SeedTerm::positive_file(resolved)) {
                            added = true;
                        }
                    }
                }
                ClipboardEntry::String(_) => {}
            }
        }
        if added {
            self.input.update(cx, |input, cx| input.focus(window, cx));
            self.sync_seeds_and_rerun(cx);
        }
        added
    }

    fn push_or_activate_seed(&mut self, term: SeedTerm) -> bool {
        if let Some(existing) = self.seeds.iter_mut().find(|s| s.target == term.target) {
            if existing.polarity == term.polarity {
                return false;
            }
            existing.polarity = term.polarity;
            return true;
        }
        if self.seeds.len() >= MAX_SEEDS {
            return false;
        }
        self.seeds.push(term);
        true
    }

    fn sync_seeds_and_rerun(&mut self, cx: &mut Context<Self>) {
        let synced = self.seeds.clone();
        self.state
            .update(cx, |state, cx| state.sync_search_seeds(synced, cx));
        self.scroll_to_top();
        self.run_search_with(true, true, cx);
        cx.notify();
    }

    pub(super) fn has_file_seed(&self, path: &Path) -> bool {
        self.seeds
            .iter()
            .any(|s| s.target.file_path() == Some(path))
    }

    /// Clears both the query text and any active similarity seeds, cancels
    /// in-flight work while keeping the warm vector cache alive, and focuses
    /// the search input for an immediate new query.
    pub(super) fn clear_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let previous = self.query_text(cx);
        self.record_recent(&previous);
        let had_text = !self.input.read(cx).value().is_empty();
        if had_text {
            self.input
                .update(cx, |input, cx| input.set_value("", window, cx));
        }
        if !self.seeds.is_empty() {
            self.seeds.clear();
            self.state
                .update(cx, |state, cx| state.sync_search_seeds(Vec::new(), cx));
        }
        self.active_concept_id = None;
        self.cancel_active_search();
        self.error = None;
        self.results = Results::default();
        self.visible.clear();
        self.groups.forget();
        self.selected = None;
        self.hovered = None;
        self.scrub = None;
        self.scroll_to_top();
        self.stop_thumbs();
        self.input.update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// Resets match mode, sensitivity, metadata filters, and result limit only.
    pub(super) fn reset_options(&mut self, cx: &mut Context<Self>) {
        if self.options.is_default() {
            return;
        }
        self.options = SearchOptions::default();
        self.scroll_to_top();
        self.run_search_with(true, true, cx);
        cx.notify();
    }

    /// Resets scope, modality, match options, and sort order back to defaults.
    pub(super) fn reset_filters(&mut self, cx: &mut Context<Self>) {
        if !self.has_active_filters() {
            return;
        }
        self.scope = SearchScope::AllFolders;
        self.kind = KindFilter::All;
        self.options = SearchOptions::default();
        self.order = Order::Relevance;
        self.groups.set_mode(ResultGrouping::None);
        self.scroll_to_top();
        self.run_search_with(true, true, cx);
        cx.notify();
    }

    pub(super) fn close_search(&mut self, cx: &mut Context<Self>) {
        self.state.update(cx, AppState::close_search);
    }

    pub(super) fn apply_recent(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.input.update(cx, |input, cx| {
            input.set_value(query, window, cx);
            input.focus(window, cx);
        });
        self.run_search_with(true, true, cx);
        cx.notify();
    }

    pub(super) fn clear_recent(&mut self, cx: &mut Context<Self>) {
        if !self.recent_queries.is_empty() {
            self.recent_queries.clear();
            cx.notify();
        }
    }

    pub(super) fn pivot_similar(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| {
            state.find_similar(path, cx);
        });
    }

    #[cfg(test)]
    pub(crate) fn set_query_for_test(
        &mut self,
        query: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.input
            .update(cx, |input, cx| input.set_value(query, window, cx));
        self.run_search_with(true, true, cx);
    }

    #[cfg(test)]
    pub(crate) fn query_text_for_test(&self, cx: &App) -> String {
        self.query_text(cx)
    }

    /// Pins the active Stage Search query, `+`/`−` file seeds, modality, scope,
    /// match mode, and sensitivity as a persistent Smart View in the sidebar (`STR-69`).
    pub(super) fn pin_current_view(&mut self, cx: &mut Context<Self>) {
        let query = self.query_text(cx);
        let seeds: Vec<crate::persist::SavedSeed> = self
            .seeds
            .iter()
            .filter_map(|term| match &term.target {
                search::SeedTarget::File(path) if path.is_absolute() => {
                    Some(crate::persist::SavedSeed {
                        path: path.clone(),
                        polarity: term.polarity,
                    })
                }
                _ => None,
            })
            .collect();
        if query.is_empty() && seeds.is_empty() {
            return;
        }
        let name = derive_smart_view_name(&query, &seeds);
        let scope = match &self.scope {
            SearchScope::AllFolders => None,
            SearchScope::Folder(dir) => Some(dir.clone()),
        };
        let view = crate::persist::SavedSmartView {
            id: String::new(),
            name,
            query,
            seeds,
            kind: self.kind,
            scope,
            mode: self.options.mode,
            sensitivity: self.options.sensitivity,
        };
        self.state
            .update(cx, |state, cx| state.pin_smart_view(view, cx));
    }

    /// Restores a pinned Smart View's full search recipe into Stage Search and
    /// immediately executes it (`STR-69`).
    pub(crate) fn apply_smart_view(
        &mut self,
        view: crate::persist::SavedSmartView,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.active_concept_id = None;
        self.input.update(cx, |input, cx| {
            input.set_value(view.query.clone(), window, cx);
        });
        self.seeds = view
            .seeds
            .into_iter()
            .map(|seed| SeedTerm {
                target: search::SeedTarget::File(seed.path),
                polarity: seed.polarity,
            })
            .collect();
        let synced = self.seeds.clone();
        self.state
            .update(cx, |state, cx| state.sync_search_seeds(synced, cx));
        self.kind = view.kind;
        self.scope = view
            .scope
            .map_or(SearchScope::AllFolders, SearchScope::Folder);
        self.options.mode = view.mode;
        self.options.sensitivity = view.sensitivity;
        self.options.size = SizeFilter::Any;
        self.options.modified = ModifiedFilter::Any;
        self.options.limit = ResultLimit::default();
        self.scroll_to_top();
        self.run_search_with(true, true, cx);
        cx.notify();
    }

    fn record_recent(&mut self, text: &str) {
        let trimmed = text.trim();
        if trimmed.chars().count() < 2 {
            return;
        }
        self.recent_queries
            .retain(|q| !q.eq_ignore_ascii_case(trimmed));
        self.recent_queries.insert(0, trimmed.to_owned());
        self.recent_queries.truncate(MAX_RECENT_QUERIES);
    }

    pub(super) fn has_positive_file_seed(&self) -> bool {
        self.seeds.iter().any(|term| {
            term.polarity == SeedPolarity::Positive
                && matches!(&term.target, search::SeedTarget::File(p) if p.is_absolute())
        })
    }

    pub(super) fn active_concept(&self, cx: &App) -> Option<crate::persist::SavedConcept> {
        let id = self.active_concept_id.as_deref()?;
        self.state
            .read(cx)
            .concepts()
            .iter()
            .find(|c| c.id == id)
            .cloned()
    }

    pub(super) fn save_current_concept(&mut self, cx: &mut Context<Self>) {
        let mut positives = Vec::new();
        let mut negatives = Vec::new();
        for term in &self.seeds {
            if let search::SeedTarget::File(path) = &term.target
                && path.is_absolute()
            {
                match term.polarity {
                    SeedPolarity::Positive => positives.push(path.clone()),
                    SeedPolarity::Negative => negatives.push(path.clone()),
                }
            }
        }
        if positives.is_empty() {
            return;
        }
        let query = self.query_text(cx);
        let name = if query.is_empty() {
            positives
                .first()
                .and_then(|p| p.file_stem())
                .and_then(|s| s.to_str())
                .map_or_else(|| "Concept".to_owned(), str::to_owned)
        } else {
            query
        };
        let Some(store) = self.store.clone() else {
            return;
        };
        let profile = self.settings.profile;
        let roots = self.state.read(cx).root_folders();
        let existing_id = self.active_concept_id.clone().unwrap_or_default();

        self.phase1_cancel.store(true, Ordering::Relaxed);
        self.search_generation += 1;
        let generation = self.search_generation;
        self.phase1_task = Some(cx.spawn(async move |this, cx| {
            let trained = cx
                .background_spawn(async move {
                    search::concepts::train_concept_from_roots(
                        &store, profile, &roots, &positives, &negatives,
                    )
                    .map(|opt| (opt, positives, negatives))
                })
                .await;
            drop(this.update(cx, |this, cx| {
                if this.search_generation != generation {
                    return;
                }
                this.phase1_task = None;
                match trained {
                    Ok((Some((weights, bias)), positives, negatives)) => {
                        let concept = crate::persist::SavedConcept {
                            id: existing_id,
                            name,
                            positives,
                            negatives,
                            weights,
                            bias,
                        };
                        let saved_id = this
                            .state
                            .update(cx, |state, cx| state.save_concept(concept, cx));
                        if let Some(id) = saved_id {
                            this.active_concept_id = Some(id);
                            this.run_concept_search(cx);
                        }
                    }
                    Ok((None, _, _)) => {
                        this.error = Some("Index example files before training a concept".into());
                        cx.notify();
                    }
                    Err(err) => {
                        this.error = Some(err.to_string());
                        cx.notify();
                    }
                }
            }));
        }));
    }

    pub(crate) fn apply_concept(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(concept) = self
            .state
            .read(cx)
            .concepts()
            .iter()
            .find(|c| c.id == id)
            .cloned()
        else {
            return;
        };
        self.input.update(cx, |input, cx| {
            input.set_value("", window, cx);
        });
        self.seeds = concept
            .positives
            .iter()
            .map(|p| SeedTerm::positive_file(p.clone()))
            .chain(
                concept
                    .negatives
                    .iter()
                    .map(|p| SeedTerm::file(p.clone(), SeedPolarity::Negative)),
            )
            .collect();
        self.active_concept_id = Some(concept.id);
        self.scroll_to_top();
        self.run_concept_search(cx);
        cx.notify();
    }

    pub(super) fn clear_active_concept(&mut self, cx: &mut Context<Self>) {
        if self.active_concept_id.take().is_some() {
            self.seeds.clear();
            self.state
                .update(cx, |state, cx| state.sync_search_seeds(Vec::new(), cx));
            self.run_search_with(true, true, cx);
            cx.notify();
        }
    }

    fn refine_active_concept(
        &mut self,
        path: PathBuf,
        polarity: SeedPolarity,
        cx: &mut Context<Self>,
    ) {
        let Some(mut concept) = self.active_concept(cx) else {
            self.active_concept_id = None;
            return;
        };
        concept.positives.retain(|p| p != &path);
        concept.negatives.retain(|p| p != &path);
        match polarity {
            SeedPolarity::Positive => concept.positives.push(path),
            SeedPolarity::Negative => concept.negatives.push(path),
        }
        if concept.positives.is_empty() {
            return;
        }
        self.seeds = concept
            .positives
            .iter()
            .map(|p| SeedTerm::positive_file(p.clone()))
            .chain(
                concept
                    .negatives
                    .iter()
                    .map(|p| SeedTerm::file(p.clone(), SeedPolarity::Negative)),
            )
            .collect();
        let Some(store) = self.store.clone() else {
            return;
        };
        let profile = self.settings.profile;
        let roots = self.state.read(cx).root_folders();
        self.phase1_cancel.store(true, Ordering::Relaxed);
        self.search_generation += 1;
        let generation = self.search_generation;
        self.phase1_task = Some(cx.spawn(async move |this, cx| {
            let trained = cx
                .background_spawn(async move {
                    let res = search::concepts::train_concept_from_roots(
                        &store,
                        profile,
                        &roots,
                        &concept.positives,
                        &concept.negatives,
                    )?;
                    if let Some((weights, bias)) = res {
                        concept.weights = weights;
                        concept.bias = bias;
                    }
                    anyhow::Ok(concept)
                })
                .await;
            drop(this.update(cx, |this, cx| {
                if this.search_generation != generation {
                    return;
                }
                this.phase1_task = None;
                match trained {
                    Ok(updated) => {
                        this.state
                            .update(cx, |state, cx| state.save_concept(updated, cx));
                        this.run_concept_search(cx);
                    }
                    Err(err) => {
                        this.error = Some(err.to_string());
                        cx.notify();
                    }
                }
            }));
        }));
    }

    fn run_concept_search(&mut self, cx: &mut Context<Self>) {
        let Some(concept) = self.active_concept(cx) else {
            self.active_concept_id = None;
            return;
        };
        let Some(store) = self.store.clone() else {
            return;
        };
        let roots = self.state.read(cx).root_folders();
        self.reconcile_scope(&roots);
        self.stop_job();
        let generation = self.search_generation;
        let profile = self.settings.profile;
        let scope = self.scope.clone();
        let kind = self.kind;
        let options = self.options;
        let query = Query {
            text: String::new(),
            kind,
            seeds: self.seeds.clone(),
            options,
        };
        self.phase1_task = Some(cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_spawn(async move {
                    let (hits, indexed, dir) = search::concepts::score_concept_roots(
                        &store, profile, &roots, &scope, &concept, kind, options,
                    )?;
                    anyhow::Ok(Results {
                        hits,
                        indexed,
                        complete: true,
                        query,
                        query_vector: dir.map(|v| Arc::from(v.as_slice())),
                        ..Results::default()
                    })
                })
                .await;
            drop(this.update(cx, |this, cx| {
                if this.search_generation != generation {
                    return;
                }
                this.phase1_task = None;
                this.apply_outcome(outcome.map_err(|e| e.to_string()), cx);
            }));
        }));
        cx.notify();
    }

    pub(super) fn has_active_query(&self, cx: &App) -> bool {
        !self.query_text(cx).is_empty()
            || !self.seeds.is_empty()
            || self.active_concept_id.is_some()
    }

    pub(super) fn has_active_filters(&self) -> bool {
        self.scope != SearchScope::AllFolders
            || self.kind != KindFilter::All
            || !self.options.is_default()
            || self.order != Order::Relevance
            || self.groups.mode() != ResultGrouping::None
    }

    pub(super) const fn is_searching(&self) -> bool {
        self.phase1_task.is_some() || self.results.semantic_pending
    }

    /// Stops background thumbnail reads and any inline hover audition when
    /// leaving Stage Search while keeping the query, results, and scroll warm.
    pub(crate) fn on_hidden(&mut self) {
        self.stop_thumbs();
        self.audition_task = None;
        if let Some(path) = self.audition_path.take()
            && self.audio_engine.is_playing_path(&path)
        {
            self.audio_engine.stop();
        }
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
            self.audition_path = None;
            cx.notify();
            return;
        }
        if let Some(prev) = self.audition_path.take()
            && self.audio_engine.is_playing_path(&prev)
        {
            self.audio_engine.stop();
        }
        let engine = self.audio_engine.clone();
        let decode_path = Arc::clone(&path);
        self.audition_path = Some(Arc::clone(&path));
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
                self.invalidate_centroids(cx);
                if let Some(job) = &self.job {
                    let _alive = job
                        .commands
                        .send(search::library::Read::Committed(entries.clone()));
                }
            }
            IndexEvent::IndexMoved => {}
            IndexEvent::Reconciled(delta) => {
                self.invalidate_centroids(cx);
                self.memory_fts = Arc::new(Mutex::new(search::fts::MemoryFts::new()));
                if let Some(job) = &self.job {
                    let _alive = job
                        .commands
                        .send(search::library::Read::Reconciled(delta.clone()));
                } else if self.state.read(cx).shows_search() {
                    if self.has_active_query(cx) {
                        self.run_search(cx);
                    }
                } else {
                    self.workspace_dirty = true;
                }
            }
            IndexEvent::StopSearch(barrier) => {
                self.stop_job();
                self.memory_fts = Arc::new(Mutex::new(search::fts::MemoryFts::new()));
                for done in &self.stopping_workers {
                    barrier.register(Arc::clone(done));
                }
                self.workspace_dirty = true;
                cx.notify();
            }
            IndexEvent::ModelState {
                settings,
                installed,
                media_installed,
                downloading_media,
                downloading,
            } => {
                let settings_changed = self.settings != *settings;
                let profile_changed = self.settings.profile != settings.profile;
                let was_installed = self.banner.core == BannerState::Installed;
                let was_media = self.banner.media == BannerState::Installed;
                let became_installed = !was_installed && *installed;
                let removed = was_installed && !*installed;
                let media_changed = was_media != *media_installed;
                self.settings = *settings;
                self.banner.core = if *installed {
                    BannerState::Installed
                } else if profile_changed || was_installed {
                    BannerState::Missing
                } else {
                    self.banner.core
                };
                self.banner.media = if *media_installed {
                    BannerState::Installed
                } else if profile_changed || was_media {
                    BannerState::Missing
                } else {
                    self.banner.media
                };
                self.banner.download = downloading.as_ref().map(|state| ActiveDownload {
                    for_media: *downloading_media,
                    state: state.clone(),
                });
                if profile_changed {
                    self.memory_fts = Arc::new(Mutex::new(search::fts::MemoryFts::new()));
                    self.invalidate_centroids(cx);
                }
                if settings_changed || became_installed || removed || media_changed {
                    self.stop_job();
                    if self.state.read(cx).shows_search() && self.has_active_query(cx) {
                        self.run_search(cx);
                    } else {
                        self.workspace_dirty = true;
                    }
                }
                cx.notify();
            }
        }
    }

    /// Cancels in-flight query execution while keeping the persistent hybrid
    /// worker thread and in-RAM vector cache warm for the next search.
    fn cancel_active_search(&mut self) {
        self.phase1_cancel.store(true, Ordering::Relaxed);
        self.phase1_task = None;
        if let Some(job) = &mut self.job {
            job.cancel_active();
        }
    }

    /// Cancels and drops any active hybrid search worker, keeping its completion
    /// handle until the OS thread exits so destructive removal waits for it.
    fn stop_job(&mut self) {
        self.phase1_cancel.store(true, Ordering::Relaxed);
        self.phase1_task = None;
        self.search_generation += 1;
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
            if self.has_active_query(cx) {
                self.run_search(cx);
            } else {
                self.results = Results::default();
                self.visible.clear();
                self.selected = None;
                cx.notify();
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
        let Some((explorer, id)) = state.current_node() else {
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
        self.run_search_with(true, false, cx);
    }

    fn run_search_with(&mut self, immediate: bool, clear_stale: bool, cx: &mut Context<Self>) {
        if self.active_concept_id.is_some() {
            if clear_stale {
                self.visible.clear();
                self.groups.set_found(None);
                self.selected = None;
            }
            self.run_concept_search(cx);
            return;
        }
        let text = self.query_text(cx);
        let seeds = self.seeds.clone();
        self.error = None;
        let query = Query {
            text,
            kind: self.kind,
            seeds,
            options: self.options,
        };
        if query.is_empty() {
            self.cancel_active_search();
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

        let on_demand = self.banner.core != BannerState::Installed
            || (query.options.mode == SearchMode::Exact
                && !query.has_seeds()
                && self.job.is_none());
        let job = self.job.as_mut().filter(|job| {
            !on_demand
                && job.roots == roots
                && job.scope == self.scope
                && job.tree_generation == tree_generation
        });
        if let Some(job) = &job
            && job.query == query
        {
            // Its results are on screen or on their way.
            if immediate {
                job.flush();
            }
            return;
        }
        if clear_stale {
            self.visible.clear();
            self.groups.set_found(None);
            self.selected = None;
            self.hovered = None;
            self.scrub = None;
        }
        if on_demand {
            self.run_phase1_only(roots, tree, query, cx);
            return;
        }
        if job.is_some_and(|job| job.request(&query, immediate)) {
            self.results.semantic_pending = query.options.mode.includes_semantic();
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
        let cancel = Arc::new(AtomicBool::new(false));
        self.phase1_cancel = Arc::clone(&cancel);
        let generation = self.search_generation;
        let store = self.store.clone();
        let profile = self.settings.profile;
        let scope = self.scope.clone();
        let memory_fts = Arc::clone(&self.memory_fts);
        self.phase1_task = Some(cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_spawn(async move {
                    let mut guard = memory_fts.lock().unwrap_or_else(PoisonError::into_inner);
                    if query.has_seeds() {
                        search::hybrid::find_similar_cached(
                            store.as_deref(),
                            profile,
                            &roots,
                            &scope,
                            tree.as_deref(),
                            &query,
                            &mut guard,
                            &cancel,
                        )
                        .map_err(|e| format!("{e:#}"))
                    } else {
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
                    }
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
        let generation = self.search_generation;
        let stop = Arc::new(AtomicBool::new(false));
        let cancel = Arc::clone(&stop);
        let epoch = Arc::new(AtomicU64::new(0));
        let worker_epoch = Arc::clone(&epoch);
        let done = Arc::new(WorkerDone::default());
        let done_signal = Arc::clone(&done);
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (tx, mut rx) = futures::channel::mpsc::unbounded();
        let updates = tx.clone();
        let request = HybridRequest {
            store: self.store.clone(),
            settings: self.settings,
            roots: roots.clone(),
            scope: self.scope.clone(),
            tree,
            query: query.clone(),
            epoch: Some(worker_epoch),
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
        let expects_semantic = query.options.mode.includes_semantic();
        self.job = Some(SearchJob {
            stop,
            epoch,
            done,
            commands: cmd_tx,
            query,
            roots,
            scope: self.scope.clone(),
            tree_generation,
        });
        self.results.semantic_pending = expects_semantic;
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
                        Ok(Some(results)) => {
                            if this.job.as_ref().is_some_and(|job| job.accepts(&results)) {
                                this.apply_outcome(Ok(results), cx);
                            }
                        }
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

    fn apply_outcome(&mut self, outcome: Result<Results, String>, cx: &mut Context<Self>) {
        match outcome {
            Ok(results) => {
                let previously_selected = self
                    .selected
                    .and_then(|ix| self.visible.get(ix))
                    .map(|hit| hit.path.clone());
                self.error = None;
                self.visible = self.order.sorted(&results.hits);
                if results.query != self.results.query {
                    self.groups.forget();
                }
                self.results = results;
                self.selected = previously_selected
                    .and_then(|path| self.visible.iter().position(|h| h.path == path))
                    .or_else(|| (!self.visible.is_empty()).then_some(0));
                self.find_groups();
                if self.groups.mode() != ResultGrouping::None {
                    self.ensure_centroids_loaded(cx);
                }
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

    /// The results start at the top, grouped or not.
    fn scroll_to_top(&mut self) {
        self.scroll = UniformListScrollHandle::new();
        self.groups.scroll_to_top();
    }

    fn set_scope(&mut self, scope: SearchScope, cx: &mut Context<Self>) {
        if self.scope != scope {
            self.scope = scope;
            self.groups.forget();
            self.scroll_to_top();
            self.run_search_with(true, true, cx);
            cx.notify();
        }
    }

    fn set_kind(&mut self, kind: KindFilter, cx: &mut Context<Self>) {
        if self.kind != kind {
            self.kind = kind;
            self.scroll_to_top();
            self.run_search_with(true, true, cx);
            cx.notify();
        }
    }

    pub(super) fn set_mode(&mut self, mode: SearchMode, cx: &mut Context<Self>) {
        if self.options.mode != mode {
            self.options.mode = mode;
            self.scroll_to_top();
            self.run_search_with(true, true, cx);
            cx.notify();
        }
    }

    pub(super) fn set_sensitivity(&mut self, sensitivity: Sensitivity, cx: &mut Context<Self>) {
        if self.options.sensitivity != sensitivity {
            self.options.sensitivity = sensitivity;
            self.scroll_to_top();
            self.run_search_with(true, false, cx);
            cx.notify();
        }
    }

    pub(super) fn set_size_filter(&mut self, size: SizeFilter, cx: &mut Context<Self>) {
        if self.options.size != size {
            self.options.size = size;
            self.scroll_to_top();
            self.run_search_with(true, false, cx);
            cx.notify();
        }
    }

    pub(super) fn set_modified_filter(&mut self, modified: ModifiedFilter, cx: &mut Context<Self>) {
        if self.options.modified != modified {
            self.options.modified = modified;
            self.scroll_to_top();
            self.run_search_with(true, false, cx);
            cx.notify();
        }
    }

    pub(super) fn set_result_limit(&mut self, limit: ResultLimit, cx: &mut Context<Self>) {
        if self.options.limit != limit {
            self.options.limit = limit;
            self.scroll_to_top();
            self.run_search_with(true, false, cx);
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
            self.scroll_to_top();
            self.find_groups();
            cx.notify();
        }
    }

    pub(super) fn set_grouping(&mut self, grouping: ResultGrouping, cx: &mut Context<Self>) {
        if self.groups.set_mode(grouping) {
            self.scroll_to_top();
            if grouping != ResultGrouping::None {
                self.ensure_centroids_loaded(cx);
            }
            self.find_groups();
            cx.notify();
        }
    }

    fn invalidate_centroids(&mut self, cx: &mut Context<Self>) {
        self.centroid_index_rev = self.centroid_index_rev.wrapping_add(1);
        self.centroid_key = None;
        if self.groups.mode() != ResultGrouping::None {
            self.ensure_centroids_loaded(cx);
        }
    }

    fn ensure_centroids_loaded(&mut self, cx: &mut Context<Self>) {
        let Some(store) = self.store.clone() else {
            return;
        };
        let roots = self.state.read(cx).root_folders();
        let profile = self.settings.profile;
        let key = (roots.clone(), profile, self.centroid_index_rev);
        if self.centroid_key.as_ref() == Some(&key) {
            return;
        }
        self.centroid_key = Some(key);
        self.centroid_gen += 1;
        let gen_id = self.centroid_gen;
        self.centroid_task = Some(cx.spawn(async move |this, cx| {
            let map = cx
                .background_spawn(async move {
                    let mut map = HashMap::new();
                    for root in &roots {
                        if let Ok(items) =
                            load_scope_centroids(&store, profile, std::slice::from_ref(root), root)
                        {
                            for item in items {
                                map.insert(item.path.clone(), item);
                            }
                        }
                    }
                    map
                })
                .await;
            let _alive = this.update(cx, |this, cx| {
                if this.centroid_gen != gen_id {
                    return;
                }
                this.centroid_task = None;
                this.centroids = Arc::new(map);
                this.find_groups();
                cx.notify();
            });
        }));
    }

    /// Finds the groups of the results on screen: a few hundred at most, so
    /// here and now.
    fn find_groups(&mut self) {
        let paths: Vec<PathBuf> = self.visible.iter().map(|h| h.path.clone()).collect();
        let found = Arrangement::find(self.groups.mode(), &paths, &self.centroids);
        self.groups.set_found(found);
    }

    fn set_layout(&mut self, layout: SearchLayout, cx: &mut Context<Self>) {
        if self.layout != layout {
            self.layout = layout;
            self.grid = None;
            self.drawn = 0..0;
            self.scroll_to_top();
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
        let query_vector = self.results.query_vector.clone();
        let query_text = self.query_text(cx);
        self.record_recent(&query_text);
        self.selected = Some(index);
        self.state.update(cx, |state, cx| {
            state.open_search_hit(&path, snippet, timestamp_ms, query_vector, present, cx);
        });
    }

    fn submit_from_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let query = self.query_text(cx);
        if query.is_empty() && self.seeds.is_empty() {
            return;
        }
        self.record_recent(&query);
        if let Some(job) = &self.job {
            job.flush();
        }
        if self.results.query.text == query
            && self.results.query.seeds == self.seeds
            && !self.visible.is_empty()
        {
            let ix = self.selected.unwrap_or(0).min(self.visible.len() - 1);
            self.open_hit(ix, false, cx);
        } else {
            self.run_search_with(true, false, cx);
            if !self.visible.is_empty() {
                self.focus_results(window, cx);
            }
        }
    }

    pub(super) fn root_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.keystroke.key.eq_ignore_ascii_case("v")
            && event.keystroke.modifiers.secondary(cx)
            && !event.keystroke.modifiers.alt
            && !event.keystroke.modifiers.shift
            && self.paste_clipboard_seed(window, cx)
        {
            cx.stop_propagation();
            window.prevent_default();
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
        self.scroll_to_selected();
        cx.notify();
    }

    fn cancel_input(&mut self, _: &CancelFilter, window: &mut Window, cx: &mut Context<Self>) {
        if !self.input.read(cx).value().is_empty() {
            let previous = self.query_text(cx);
            self.record_recent(&previous);
            self.input
                .update(cx, |input, cx| input.set_value("", window, cx));
            self.run_search(cx);
        } else if !self.seeds.is_empty() {
            let last = self.seeds.len() - 1;
            self.remove_seed(last, cx);
        } else {
            self.state.update(cx, AppState::close_search);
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
        let to = match self.groups.layout() {
            // By the results as drawn: never onto one folded away.
            Some(layout) => {
                let slot = layout.slot_of(from).map(|slot| layout.step(motion, slot));
                match layout.slots.get(slot.unwrap_or(0)) {
                    Some(slot) => slot.item,
                    None => return,
                }
            }
            None => tile_after(motion, from, self.visible.len(), columns),
        };
        self.selected = Some(to);
        self.ring = true;
        self.scroll_to_selected();
        cx.notify();
    }

    /// Brings the selected result, or the stack it is folded behind, on
    /// screen.
    fn scroll_to_selected(&mut self) {
        let Some(selected) = self.selected else {
            return;
        };
        if let Some(layout) = self.groups.layout().cloned() {
            if let Some(slot) = layout.slot_of(selected) {
                self.groups
                    .scroll()
                    .scroll_to_item(layout.row_of(slot), ScrollStrategy::Nearest);
            }
        } else if let Some(grid) = self.grid {
            self.scroll
                .scroll_to_item(grid.row_of(selected), ScrollStrategy::Nearest);
        }
    }

    /// The selected result as drawn: the one its stack shows, if it is
    /// folded away.
    fn selected_drawn(&self) -> Option<usize> {
        let selected = self.selected?;
        match self.groups.layout() {
            Some(layout) => Some(layout.slots[layout.slot_of(selected)?].item),
            None => Some(selected),
        }
    }

    fn open_selected(&mut self, _: &OpenTile, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(ix) = self.selected_drawn() {
            self.open_hit(ix, false, cx);
        }
    }

    fn present_selected(&mut self, _: &Present, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(ix) = self.selected_drawn() {
            self.open_hit(ix, true, cx);
        }
    }

    fn focus_previous(&mut self, _: &FocusPreviousTile, _: &mut Window, cx: &mut Context<Self>) {
        self.move_selection(TileMotion::Previous, cx);
    }

    fn focus_next(&mut self, _: &FocusNextTile, _: &mut Window, cx: &mut Context<Self>) {
        self.move_selection(TileMotion::Next, cx);
    }

    fn focus_above(&mut self, _: &FocusTileAbove, window: &mut Window, cx: &mut Context<Self>) {
        let selected = self.selected.unwrap_or(0);
        let on_top = match self.groups.layout() {
            Some(layout) => layout
                .slot_of(selected)
                .is_none_or(|slot| layout.is_in_first_row(slot)),
            None => selected < self.grid.map_or(1, |g| g.columns),
        };
        if on_top {
            self.ring = false;
            self.input.update(cx, |input, cx| input.focus(window, cx));
            cx.notify();
            return;
        }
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
            if !keep.contains(path.as_ref()) {
                load.stop.store(true, Ordering::Relaxed);
            }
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

    fn wanted(&mut self, window: &Window, cx: &App) -> Vec<ThumbWant> {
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
        let shown: Vec<usize> = if let Some(layout) = self.groups.layout() {
            layout
                .slots_around(self.drawn.clone())
                .map(|slot| slot.item)
                .collect()
        } else {
            let drawn = self.drawn.start.min(grid.rows)..self.drawn.end.min(grid.rows);
            let below = drawn.end..(drawn.end + 1).min(grid.rows);
            let above = drawn.start.saturating_sub(1)..drawn.start;
            [drawn, below, above]
                .into_iter()
                .flat_map(|rows| rows.start * grid.columns..rows.end * grid.columns)
                .collect()
        };
        let texts = self.layout == SearchLayout::Grid;
        let mut paths: Vec<Arc<Path>> = shown
            .into_iter()
            .filter_map(|ix| self.visible.get(ix))
            .filter(|hit| texts || hit.is_image() || hit.is_audio() || hit.is_video())
            .map(|hit| hit.path.as_path().into())
            .filter(|path: &Arc<Path>| path.is_absolute())
            .collect();
        paths.truncate(self.thumbs.affordable(&paths, fit));
        paths
            .into_iter()
            .filter_map(|path| {
                let Reading { held } = self.thumbs.wants(&path, generation, fit)?;
                let name = path.file_name().unwrap_or(path.as_os_str());
                Some(ThumbWant {
                    name: name.to_string_lossy().into_owned().into(),
                    path,
                    held,
                    fit,
                    tree: generation,
                })
            })
            .collect()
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
        self.loading.insert(key, Load { _task: task, stop });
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

fn derive_smart_view_name(query: &str, seeds: &[crate::persist::SavedSeed]) -> String {
    let trimmed = query.trim();
    let first_seed_name = seeds.first().map(|seed| {
        seed.path
            .file_name()
            .unwrap_or(seed.path.as_os_str())
            .to_string_lossy()
            .into_owned()
    });
    match (trimmed.is_empty(), first_seed_name) {
        (false, None) => trimmed.to_owned(),
        (false, Some(seed)) => format!("{trimmed} · {seed}"),
        (true, Some(seed)) => format!("Similar to {seed}"),
        (true, None) => "Smart View".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AnyWindowHandle, AppContext as _, ElementId, Entity, TestAppContext};

    use crate::stage::grouping::ResultGrouping;
    use crate::{AppView, Session, StageView};

    #[test]
    fn reused_worker_ignores_late_replies_for_previous_query_and_modality() {
        use super::{KindFilter, Query, Results, SearchJob};

        let (commands, _rx) = std::sync::mpsc::channel();
        let mut job = SearchJob {
            commands,
            stop: super::Arc::default(),
            epoch: super::Arc::default(),
            done: super::Arc::default(),
            query: Query {
                text: "drums".into(),
                ..Query::default()
            },
            roots: Vec::new(),
            scope: super::SearchScope::AllFolders,
            tree_generation: 0,
        };
        let mut reply = Results {
            query: job.query.clone(),
            ..Results::default()
        };
        assert!(job.accepts(&reply));
        let mut next = job.query.clone();
        next.text = "drums 128".into();
        assert!(job.request(&next, false));
        assert!(!job.accepts(&reply));
        reply.query.clone_from(&next);
        next.kind = KindFilter::Audio;
        assert!(job.request(&next, true));
        assert!(!job.accepts(&reply));
        reply.query = next;
        assert!(job.accepts(&reply));
    }

    fn open_seeded_similar_workspace(
        cx: &mut TestAppContext,
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        AnyWindowHandle,
        Entity<AppView>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let store = tempfile::tempdir().unwrap();

        let seed_wav = root.join("kick_808.wav");
        let close_wav = root.join("kick_909.wav");
        let close_img = root.join("drum_machine.png");
        let far_txt = root.join("unrelated.txt");

        crate::audio::decode::write_test_wav(
            &seed_wav,
            16_000,
            1,
            &[1200i16; 1600],
            Some(128.0),
            None,
        )
        .unwrap();
        crate::audio::decode::write_test_wav(
            &close_wav,
            16_000,
            1,
            &[900i16; 1600],
            Some(128.0),
            None,
        )
        .unwrap();
        image::RgbImage::from_pixel(24, 24, image::Rgb([220, 80, 40]))
            .save(&close_img)
            .unwrap();
        std::fs::write(&far_txt, "Completely unrelated shopping note.\n").unwrap();

        let make_vec = |a: usize, b: usize, w: f32| -> Vec<f32> {
            let mut v = vec![0.0_f32; crate::search::backend::WIDTH];
            v[a] = w;
            v[b] = (1.0 - w * w).sqrt();
            v
        };
        crate::search::seed_vectors_for_test(
            store.path(),
            &root,
            &[
                (&seed_wav, make_vec(0, 1, 1.0), Vec::new()),
                (&close_wav, make_vec(0, 1, 0.96), Vec::new()),
                (&close_img, make_vec(0, 1, 0.89), Vec::new()),
                (&far_txt, make_vec(4, 5, 1.0), Vec::new()),
            ],
        )
        .unwrap();

        let session = Session {
            search_dir: Some(store.path().to_owned()),
            ..Session::default()
        };
        let (handle, view) = crate::testing::open_app(cx, root, session);
        (dir, store, handle, view)
    }

    fn trigger_find_similar_from_audio_stage(
        cx: &mut TestAppContext,
        handle: AnyWindowHandle,
        view: &Entity<AppView>,
    ) {
        let kick_row = cx.read_entity(view, |v, cx| {
            let state = v.state().read(cx);
            let e = state.explorer().unwrap();
            e.rows()
                .iter()
                .copied()
                .find(|&id| e.tree().name(id) == "kick_808.wav")
                .unwrap()
                .index()
        });
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.click(("row", kick_row), cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.find("stage-audio").visible());
            w.click("stage-find-similar", cx);
        })
        .unwrap();
        cx.run_until_parked();
    }

    #[gpui_kit::test]
    fn find_similar_end_to_end_cross_modal_and_modality_filtering(cx: &mut TestAppContext) {
        let (_dir, _store, handle, view) = open_seeded_similar_workspace(cx);
        trigger_find_similar_from_audio_stage(cx, handle, &view);

        // Stage Search opens with removable seed chip and cross-modal hits.
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert_eq!(
                w.find("search-seed-chip").label(),
                Some("Similar to: kick_808.wav")
            );
            assert_eq!(w.find(("search-hit", 0usize)).label(), Some("kick_909.wav"));
            assert_eq!(
                w.find(("search-hit", 1usize)).label(),
                Some("drum_machine.png")
            );
            assert!(w.try_find(("search-hit", 2usize)).is_none());
            // Modality pill filtering: Images (index 1) keeps only `drum_machine.png`.
            w.within("search-kind").click(ElementId::from(1usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert_eq!(
                w.find(("search-hit", 0usize)).label(),
                Some("drum_machine.png")
            );
            assert!(w.try_find(("search-hit", 1usize)).is_none());
            // Dismissing the chip via `×` clears the similarity search.
            w.click("search-seed-clear", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.try_find("search-seed-chip").is_none());
            assert!(w.find("search-idle").visible());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn find_similar_history_preserves_seed_across_open_and_chained_similar(
        cx: &mut TestAppContext,
    ) {
        let (_dir, _store, handle, view) = open_seeded_similar_workspace(cx);
        trigger_find_similar_from_audio_stage(cx, handle, &view);

        // Open `kick_909.wav`, then Go Back: restores Stage Search with seed intact.
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.click(("search-hit", 0usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            cx.read_entity(&view, |v, cx| v.state().read(cx).stage_view()),
            StageView::FolderFile
        );
        cx.update_window(handle, |_, w, cx| {
            w.dispatch_action(Box::new(crate::keys::GoBack), cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert_eq!(
                w.find("search-seed-chip").label(),
                Some("Similar to: kick_808.wav")
            );
            w.right_click(("search-hit", 1usize), cx);
        })
        .unwrap();
        cx.run_until_parked();

        // Chaining Find Similar from a hit pushes a second seed onto Back/Forward history.
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            let mut controls = w.within("popup-menu");
            let id = controls
                .find_by_label("Find Similar")
                .path()
                .last()
                .cloned()
                .expect("menu item id");
            controls.click(id, cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert_eq!(
                w.find("search-seed-chip").label(),
                Some("Similar to: drum_machine.png")
            );
            w.dispatch_action(Box::new(crate::keys::GoBack), cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert_eq!(
                w.find("search-seed-chip").label(),
                Some("Similar to: kick_808.wav")
            );
            w.dispatch_action(Box::new(crate::keys::GoForward), cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert_eq!(
                w.find("search-seed-chip").label(),
                Some("Similar to: drum_machine.png")
            );
        })
        .unwrap();
    }

    fn open_vector_algebra_workspace(
        cx: &mut TestAppContext,
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        std::path::PathBuf,
        AnyWindowHandle,
        Entity<AppView>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let store = tempfile::tempdir().unwrap();

        let seed_a = root.join("warm_pad.wav");
        let seed_b = root.join("bright_lead.wav");
        let blend = root.join("warm_bright.wav");
        let warm_only = root.join("warm_dark.wav");
        let bright_only = root.join("cold_lead.wav");

        for f in [&seed_a, &seed_b, &blend, &warm_only, &bright_only] {
            crate::audio::decode::write_test_wav(f, 16_000, 1, &[800i16; 1600], None, None)
                .unwrap();
        }

        let unit2 = |x: f32, y: f32| -> Vec<f32> {
            let mut v = vec![0.0_f32; crate::search::backend::WIDTH];
            let norm = (x * x + y * y).sqrt();
            v[0] = x / norm;
            v[1] = y / norm;
            v
        };
        crate::search::seed_vectors_for_test(
            store.path(),
            &root,
            &[
                (&seed_a, unit2(1.0, 0.0), Vec::new()),
                (&seed_b, unit2(0.0, 1.0), Vec::new()),
                (&blend, unit2(0.72, 0.72), Vec::new()),
                (&warm_only, unit2(0.95, 0.10), Vec::new()),
                (&bright_only, unit2(0.10, 0.95), Vec::new()),
            ],
        )
        .unwrap();

        let session = Session {
            search_dir: Some(store.path().to_owned()),
            ..Session::default()
        };
        let (handle, view) = crate::testing::open_app(cx, root, session);
        (dir, store, seed_a, handle, view)
    }

    #[gpui_kit::test]
    fn multi_seed_vector_algebra_steering_polarity_flip_and_clipboard_paste(
        cx: &mut TestAppContext,
    ) {
        let (_dir, _store, seed_a, handle, view) = open_vector_algebra_workspace(cx);

        // Start Find Similar from `warm_pad.wav`: `warm_dark.wav` ranks first, `warm_bright.wav` second.
        cx.update_entity(&view, |v, cx| {
            v.state().update(cx, |s, cx| s.find_similar(seed_a, cx));
        });
        cx.run_until_parked();
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert_eq!(
                w.find("search-seed-chip").label(),
                Some("Similar to: warm_pad.wav")
            );
            assert_eq!(
                w.find(("search-hit", 0usize)).label(),
                Some("warm_dark.wav")
            );
            assert_eq!(
                w.find(("search-hit", 1usize)).label(),
                Some("warm_bright.wav")
            );
            // Right-click `warm_dark.wav` and choose "Less like this" (`−`).
            w.right_click(("search-hit", 0usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            let mut controls = w.within("popup-menu");
            let id = controls
                .find_by_label("Less like this")
                .path()
                .last()
                .cloned()
                .expect("Less like this menu item");
            controls.click(id, cx);
        })
        .unwrap();
        cx.run_until_parked();

        // Both chips show (`+` warm_pad, `−` warm_dark), and `warm_dark` is excluded while `warm_bright` stays.
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert_eq!(
                w.find("search-seed-chip").label(),
                Some("More like: warm_pad.wav")
            );
            assert_eq!(
                w.find(("search-seed-chip", 1usize)).label(),
                Some("Less like: warm_dark.wav")
            );
            assert_eq!(
                w.find(("search-hit", 0usize)).label(),
                Some("warm_bright.wav")
            );
            // Flip the second chip from `−` to `+` via its polarity toggle button.
            w.click(("search-seed-polarity", 1usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert_eq!(
                w.find(("search-seed-chip", 1usize)).label(),
                Some("More like: warm_dark.wav")
            );
            // Remove the second seed chip via its close button.
            w.click(("search-seed-clear", 1usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.try_find(("search-seed-chip", 1usize)).is_none());
            assert_eq!(
                w.find("search-seed-chip").label(),
                Some("Similar to: warm_pad.wav")
            );
        })
        .unwrap();

        // Clipboard image paste attaches a "Clipboard image" positive seed chip.
        let mut png_bytes = Vec::new();
        image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            4,
            4,
            image::Rgb([180, 90, 40]),
        ))
        .write_to(
            &mut std::io::Cursor::new(&mut png_bytes),
            image::ImageFormat::Png,
        )
        .unwrap();
        let clip_img = gpui_kit::Image::from_bytes(gpui_kit::ImageFormat::Png, png_bytes);
        cx.update(|cx| cx.write_to_clipboard(gpui_kit::ClipboardItem::new_image(&clip_img)));
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.click("search-paste-image", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert_eq!(
                w.find(("search-seed-chip", 1usize)).label(),
                Some("More like: Clipboard image")
            );
        })
        .unwrap();
    }

    fn seed_grouped_search_dir() -> (tempfile::TempDir, tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let store = tempfile::tempdir().unwrap();

        let burst_1 = root.join("beach_burst_1.jpg");
        let burst_2 = root.join("beach_burst_2.jpg");
        let burst_3 = root.join("beach_burst_3.jpg");
        let studio_1 = root.join("beach_studio_notes.txt");
        let studio_2 = root.join("beach_studio_mix.txt");
        for img_path in [&burst_1, &burst_2, &burst_3] {
            image::RgbImage::from_pixel(16, 16, image::Rgb([220, 140, 60]))
                .save(img_path)
                .unwrap();
        }
        std::fs::write(&studio_1, "beach studio mixing notes\n").unwrap();
        std::fs::write(&studio_2, "beach studio mastering chain\n").unwrap();

        let vec_in_plane = |cos: f32, axis: usize| -> Vec<f32> {
            let mut v = vec![0.0_f32; crate::search::backend::WIDTH];
            v[0] = cos;
            v[axis] = (1.0 - cos * cos).max(0.0).sqrt();
            v
        };
        let pair_vec = |a: usize, b: usize, cos: f32| -> Vec<f32> {
            let mut v = vec![0.0_f32; crate::search::backend::WIDTH];
            v[a] = cos;
            v[b] = (1.0 - cos * cos).max(0.0).sqrt();
            v
        };
        crate::search::seed_vectors_for_test(
            store.path(),
            &root,
            &[
                (&burst_1, vec_in_plane(1.0, 1), Vec::new()),
                (&burst_2, vec_in_plane(0.98, 1), Vec::new()),
                (&burst_3, vec_in_plane(0.97, 2), Vec::new()),
                (&studio_1, pair_vec(4, 5, 1.0), Vec::new()),
                (&studio_2, pair_vec(4, 5, 0.85), Vec::new()),
            ],
        )
        .unwrap();
        (dir, store, root)
    }

    /// The seeded files, found: a search for "beach" on the stage.
    fn beach_search(
        cx: &mut TestAppContext,
    ) -> (
        [tempfile::TempDir; 2],
        AnyWindowHandle,
        Entity<super::StageSearch>,
    ) {
        let (dir, store, root) = seed_grouped_search_dir();

        let session = Session {
            search_dir: Some(store.path().to_owned()),
            ..Session::default()
        };
        let (handle, view) = crate::testing::open_app(cx, root, session);

        // Open Stage Search and search "beach" so all 5 files match immediately.
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.click("title-search", cx);
        })
        .unwrap();
        cx.run_until_parked();
        let search_entity = cx.read_entity(&view, |v, cx| v.stage().read(cx).search().clone());
        cx.update_window(handle, |_, w, cx| {
            search_entity.update(cx, |s, cx| {
                s.input
                    .update(cx, |input, cx| input.set_value("beach", w, cx));
                s.run_search_with(true, true, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(cx.read_entity(&search_entity, |s, _| s.visible.len()), 5);
        ([dir, store], handle, search_entity)
    }

    #[gpui_kit::test]
    fn another_order_or_layout_shows_the_groups_from_the_top(cx: &mut TestAppContext) {
        let (_dirs, handle, search) = beach_search(cx);
        search.update(cx, |s, cx| s.set_grouping(ResultGrouping::Stacks, cx));
        // Too low for the results: there is somewhere to scroll to.
        let low = gpui_kit::size(gpui_kit::px(700.), gpui_kit::px(260.));
        cx.simulate_window_resize(handle, low);
        cx.run_until_parked();
        let scrolled = |cx: &mut TestAppContext| {
            cx.update_window(handle, |_, w, cx| w.render_frame(cx))
                .unwrap();
            search.update(cx, |s, _| s.groups.scroll().offset().y)
        };
        let scroll_down = |cx: &mut TestAppContext| {
            search.update(cx, |s, _| {
                let down = gpui_kit::point(gpui_kit::px(0.), gpui_kit::px(-40.));
                s.groups.scroll().set_offset(down);
            });
            assert_eq!(scrolled(cx), gpui_kit::px(-40.));
        };
        scroll_down(cx);
        search.update(cx, |s, cx| s.set_order(super::Order::Name, cx));
        assert_eq!(scrolled(cx), gpui_kit::px(0.));
        scroll_down(cx);
        search.update(cx, |s, cx| s.set_layout(super::SearchLayout::List, cx));
        assert_eq!(scrolled(cx), gpui_kit::px(0.));
    }

    #[gpui_kit::test]
    fn stage_search_similarity_stacks_and_topic_grouping(cx: &mut TestAppContext) {
        let (_dirs, handle, search_entity) = beach_search(cx);

        // The same search asked for again, of a worker that has answered it,
        // keeps its results on screen.
        let (commands, _worker) = std::sync::mpsc::channel();
        search_entity.update(cx, |s, cx| {
            s.banner.core = super::BannerState::Installed;
            s.job = Some(super::SearchJob {
                commands,
                stop: super::Arc::default(),
                epoch: super::Arc::default(),
                done: super::Arc::default(),
                query: s.results.query.clone(),
                roots: s.state.read(cx).root_folders(),
                scope: s.scope.clone(),
                tree_generation: s.state.read(cx).staged().0,
            });
            s.run_search_with(true, true, cx);
            assert_eq!(s.visible.len(), 5);
            s.job = None;
        });

        // Switch to Similarity Stacks: 3 burst photos collapse into 1 leader with ×3 badge.
        cx.update_window(handle, |_, _, cx| {
            search_entity.update(cx, |s, cx| {
                s.set_grouping(ResultGrouping::Stacks, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        let drawn = |cx: &mut TestAppContext| {
            cx.update_window(handle, |_, w, cx| w.render_frame(cx))
                .unwrap();
            cx.read_entity(&search_entity, |s, _| {
                s.groups.layout().unwrap().slots.clone()
            })
        };
        let collapsed_count = drawn(cx).len();
        assert_eq!(
            collapsed_count, 3,
            "5 hits collapse to 1 burst stack + 2 notes"
        );

        // Click the ×3 stack badge to expand inline to all 5 items.
        let (stack_id, ..) = drawn(cx)
            .iter()
            .find_map(|slot| slot.role.badge())
            .expect("burst stack exists");
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.find(("search-stack-badge", stack_id)).visible());
            w.click(("search-stack-badge", stack_id), cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            drawn(cx).len(),
            5,
            "expanding stack reveals all 3 burst members inline"
        );

        // Switch to Topic Clusters: renders collapsible labeled headers.
        cx.update_window(handle, |_, _, cx| {
            search_entity.update(cx, |s, cx| {
                s.set_grouping(ResultGrouping::Topics, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.find(("search-topic-header", 0usize)).visible());
            assert!(w.find(("search-topic-header", 1usize)).visible());
            // Clicking header 0 collapses it.
            w.click(("search-topic-header", 0usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert!(cx.read_entity(&search_entity, |s, _| s.groups.topic(0).unwrap().1));
    }
}

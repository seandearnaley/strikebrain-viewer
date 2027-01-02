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

use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};

use explorer::{KindFilter, NodeId};
use futures::StreamExt as _;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::{
    App, AppContext as _, ClipboardEntry, Context, Entity, EventEmitter, FocusHandle, Focusable,
    KeyDownEvent, ScrollStrategy, SharedString, Subscription, SvgRenderer, Task,
    UniformListScrollHandle, Window,
};

use super::Load;
use crate::audio::{AudioEngine, Audition};
use crate::explorer_panel::{DoneGuard, IndexEvent, ModelDownloadState, SearchHold, WorkerDone};
use crate::keys::{
    CancelFilter, FocusFirstTile, FocusLastTile, FocusNextTile, FocusPreviousTile, FocusTileAbove,
    FocusTileBelow, FocusTilePageDown, FocusTilePageUp, OpenTile, Present,
};
use crate::persist::SavedConcept;
use crate::search::{
    self, Hit, HybridRequest, ModifiedFilter, Order, Query, ResultLimit, Results, SearchMode,
    SearchOptions, SearchScope, SearchSettings, SeedPolarity, SeedTerm, Sensitivity, SizeFilter,
    slab::CentroidItem, slab_cache,
};
use crate::stage::gallery::disk_cache::DiskCache;
use crate::stage::gallery::grid::Grid;
use crate::stage::gallery::read::{self as thumb_read, Read as ThumbRead};
use crate::stage::gallery::thumbs::{Reading, THUMBNAIL_BYTES, Thumbs};
use crate::stage::grouping::{Arrangement, Groups, ResultGrouping};
use crate::state::{AppState, SearchRecipe, TileMotion, tile_after};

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

const NOT_INDEXED: &str = "Index example files before training a concept";
const LAST_EXAMPLE: &str = "Add another example to this concept before excluding its last one";
const MISSING_EXAMPLES: &str =
    "Open all folders containing this concept's examples before refining";

/// Actions emitted by [`StageSearch`] up to [`crate::AppView`].
pub(crate) enum StageSearchEvent {
    DownloadModel,
    DownloadMedia,
    RetryDownload,
    CancelDownload,
}

struct ThumbWant {
    path: Arc<Path>,
    name: SharedString,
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

    fn has_yet_to_answer_past(&self, results: &Results) -> bool {
        !self.query.is_empty() && !self.accepts(results)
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

#[derive(Default)]
enum ResultVectors {
    #[default]
    Unread,
    OfIndexed(HashMap<PathBuf, CentroidItem>),
    NothingIndexed,
    Unreadable,
}

impl ResultVectors {
    fn group_alike(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::OfIndexed(vectors), Self::OfIndexed(others)) => {
                let bits = |item: &CentroidItem| item.centroid.map(f32::to_bits);
                vectors.len() == others.len()
                    && vectors
                        .iter()
                        .all(|(path, item)| others.get(path).map(bits) == Some(bits(item)))
            }
            _ => std::mem::discriminant(self) == std::mem::discriminant(other),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Freshness {
    #[default]
    Fresh,
    Refreshing,
    Stale,
    Held,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Lesson {
    New {
        name: String,
        positives: Vec<PathBuf>,
        negatives: Vec<PathBuf>,
    },
    Example {
        concept: String,
        path: PathBuf,
        polarity: SeedPolarity,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Searched {
    Concept(String),
    Terms { text: String, seeds: Vec<SeedTerm> },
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
    audition: Audition,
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
    vectors: ResultVectors,
    vector_task: Option<Task<()>>,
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
    chosen_by_person: Option<PathBuf>,
    ring: bool,
    hovered: Option<usize>,
    /// Active hover-scrubbing `(card_index, frame_index)` for video search cards.
    scrub: Option<(usize, usize)>,
    hover_strip: Option<(Arc<Path>, Vec<Arc<gpui_kit::RenderImage>>)>,
    hover_strip_load: Option<(Arc<Path>, Load)>,
    error: Option<String>,
    job: Option<SearchJob>,
    stopping_workers: Vec<Arc<WorkerDone>>,
    phase1_task: Option<Task<()>>,
    phase1_cancel: Arc<AtomicBool>,
    memory_fts: Arc<Mutex<search::fts::MemoryFts>>,
    freshness: Freshness,
    hold: SearchHold,
    training: Option<Task<()>>,
    to_learn: VecDeque<(Searched, Lesson)>,
    unlearned: Option<(Searched, SharedString)>,
    search_generation: u64,
    last_tree_generation: u64,
    last_deleted_rev: u64,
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
    fn drop_images(&mut self, cx: &mut App) {
        self.hover_strip_load = None;
        let frames = self
            .hover_strip
            .take()
            .into_iter()
            .flat_map(|(_, frames)| frames);
        for image in frames.chain(self.thumbs.drain()) {
            cx.drop_image(image, None);
        }
    }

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
            resources: session.indexing_resources,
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
        cx.on_release(Self::drop_images).detach();
        let (last_tree_generation, last_deleted_rev, last_roots) = {
            let model = state.read(cx);
            (model.staged().0, model.deleted_rev(), model.root_folders())
        };
        Self {
            state,
            store,
            settings,
            audition: Audition::new(audio_engine.clone()),
            audio_engine,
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
            vectors: ResultVectors::default(),
            vector_task: None,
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
            chosen_by_person: None,
            ring: false,
            hovered: None,
            scrub: None,
            hover_strip: None,
            hover_strip_load: None,
            error: None,
            job: None,
            stopping_workers: Vec::new(),
            phase1_task: None,
            phase1_cancel: Arc::new(AtomicBool::new(false)),
            memory_fts: Arc::new(Mutex::new(search::fts::MemoryFts::new())),
            freshness: Freshness::default(),
            hold: SearchHold::default(),
            training: None,
            to_learn: VecDeque::new(),
            unlearned: None,
            search_generation: 0,
            last_tree_generation,
            last_deleted_rev,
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
        let stale = self.freshness == Freshness::Stale;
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

    fn recipe(&self, cx: &App) -> SearchRecipe {
        SearchRecipe {
            text: self.query_text(cx),
            seeds: self.seeds.clone(),
            kind: self.kind,
            scope: self.scope.clone(),
            options: self.options,
            order: self.order,
            concept: self.active_concept_id.clone(),
        }
    }

    fn keep_recipe(&self, cx: &mut Context<Self>) {
        let recipe = self.recipe(cx);
        self.state
            .update(cx, |state, cx| state.keep_search_recipe(recipe, cx));
    }

    /// Searches again for what a step of Back/Forward history searched for.
    pub(crate) fn restore(
        &mut self,
        recipe: SearchRecipe,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.input
            .update(cx, |input, cx| input.set_value(recipe.text, window, cx));
        self.seeds = recipe.seeds;
        self.kind = recipe.kind;
        self.scope = recipe.scope;
        self.options = recipe.options;
        self.sort_by(recipe.order, cx);
        self.active_concept_id = recipe.concept;
        let concept = self.active_concept(cx);
        if let Some(concept) = &concept {
            self.seeds = examples_as_seeds(concept);
        }
        self.active_concept_id = concept.map(|concept| concept.id);
        self.scroll_to_top();
        self.run_search_with(true, true, cx);
        cx.notify();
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
                        if self.seeds.len() >= MAX_SEEDS {
                            break;
                        }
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
            self.active_concept_id = None;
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
        self.seeds.clear();
        self.active_concept_id = None;
        self.audition.stop();
        self.keep_recipe(cx);
        self.cancel_active_search();
        self.error = None;
        self.results = Results::default();
        self.visible.clear();
        self.groups.forget();
        self.selected = None;
        self.chosen_by_person = None;
        self.hovered = None;
        self.scrub = None;
        self.clear_hover_strip(Some(window), cx);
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

    pub(super) fn reset_metadata_filters(&mut self, cx: &mut Context<Self>) {
        if self.options.filter_count() == 0 {
            return;
        }
        self.options.size = SizeFilter::Any;
        self.options.modified = ModifiedFilter::Any;
        self.options.limit = ResultLimit::default();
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
        self.read_vectors(cx);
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
        view: &crate::persist::SavedSmartView,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let recipe = SearchRecipe {
            order: self.order,
            ..SearchRecipe::from(view)
        };
        self.restore(recipe, window, cx);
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

    pub(super) fn fits_a_smart_view(&self) -> bool {
        self.active_concept_id.is_none()
            && self.seeds.iter().all(
                |term| matches!(&term.target, search::SeedTarget::File(path) if path.is_absolute()),
            )
    }

    pub(super) fn has_positive_file_seed(&self) -> bool {
        self.seeds.iter().any(|term| {
            term.polarity == SeedPolarity::Positive
                && matches!(&term.target, search::SeedTarget::File(p) if p.is_absolute())
        })
    }

    pub(super) fn active_concept(&self, cx: &App) -> Option<SavedConcept> {
        let id = self.active_concept_id.as_deref()?;
        self.state
            .read(cx)
            .concepts()
            .iter()
            .find(|c| c.id == id)
            .cloned()
    }

    fn example_files(&self) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let of = |polarity| {
            let seeds = self.seeds.iter().filter(|seed| seed.polarity == polarity);
            let files = seeds.filter_map(|seed| seed.target.file_path());
            let absolute = files.filter(|path| path.is_absolute());
            absolute.map(Path::to_path_buf).collect()
        };
        (of(SeedPolarity::Positive), of(SeedPolarity::Negative))
    }

    pub(super) fn save_current_concept(&mut self, cx: &mut Context<Self>) {
        let (positives, negatives) = self.example_files();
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
        let lesson = Lesson::New {
            name,
            positives,
            negatives,
        };
        self.learn(lesson, cx);
    }

    fn searched(&self, cx: &App) -> Searched {
        self.active_concept_id.clone().map_or_else(
            || Searched::Terms {
                text: self.query_text(cx),
                seeds: self.seeds.clone(),
            },
            Searched::Concept,
        )
    }

    fn learn(&mut self, lesson: Lesson, cx: &mut Context<Self>) {
        if self.training.is_none() && self.to_learn.is_empty() {
            self.unlearned = None;
        }
        self.to_learn.push_back((self.searched(cx), lesson));
        self.learn_next(cx);
    }

    fn not_learned(
        &mut self,
        about: Searched,
        why: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        self.unlearned = Some((about, why.into()));
        cx.notify();
    }

    fn lesson_as_saved_now(&self, lesson: Lesson, cx: &App) -> Option<SavedConcept> {
        match lesson {
            Lesson::New {
                name,
                positives,
                negatives,
            } => Some(SavedConcept {
                name,
                positives,
                negatives,
                ..SavedConcept::default()
            }),
            Lesson::Example {
                concept,
                path,
                polarity,
            } => {
                let concepts = self.state.read(cx).concepts();
                let mut concept = concepts.iter().find(|c| c.id == concept)?.clone();
                concept.positives.retain(|p| p != &path);
                concept.negatives.retain(|p| p != &path);
                match polarity {
                    SeedPolarity::Positive => concept.positives.push(path),
                    SeedPolarity::Negative => concept.negatives.push(path),
                }
                Some(concept)
            }
        }
    }

    fn learn_next(&mut self, cx: &mut Context<Self>) {
        if self.training.is_some() || self.hold == SearchHold::Stopped {
            return;
        }
        let Some(store) = self.store.clone() else {
            self.to_learn.clear();
            return;
        };
        let (example, concept, about) = loop {
            let Some((about, lesson)) = self.to_learn.pop_front() else {
                return;
            };
            let example = match &lesson {
                Lesson::New { .. } => None,
                Lesson::Example { path, .. } => Some(path.clone()),
            };
            match self.lesson_as_saved_now(lesson, cx) {
                Some(concept) if concept.positives.is_empty() => {
                    self.not_learned(about, LAST_EXAMPLE, cx);
                }
                Some(concept) => break (example, concept, about),
                None => {}
            }
        };
        let profile = self.settings.profile;
        let roots = self.state.read(cx).root_folders();
        self.training = Some(cx.spawn(async move |this, cx| {
            let (outcome, concept) = cx
                .background_spawn(async move {
                    let train = || {
                        if let Some(path) = &example
                            && !has_vector(&store, profile, &roots, path)?
                        {
                            return Ok(search::concepts::TrainOutcome::NotIndexed);
                        }
                        search::concepts::train_concept_from_roots(
                            &store,
                            profile,
                            &roots,
                            &concept.positives,
                            &concept.negatives,
                            &concept.example_vectors,
                            example.is_some(),
                        )
                    };
                    (train(), concept)
                })
                .await;
            drop(this.update(cx, |this, cx| {
                this.training = None;
                this.learned(outcome, concept, about, cx);
                this.learn_next(cx);
                cx.notify();
            }));
        }));
        cx.notify();
    }

    fn learned(
        &mut self,
        outcome: anyhow::Result<search::concepts::TrainOutcome>,
        concept: SavedConcept,
        about: Searched,
        cx: &mut Context<Self>,
    ) {
        let trained = match outcome {
            Ok(search::concepts::TrainOutcome::Trained(trained)) => trained,
            Ok(search::concepts::TrainOutcome::MissingExamples) => {
                return self.not_learned(about, MISSING_EXAMPLES, cx);
            }
            Ok(search::concepts::TrainOutcome::NotIndexed) => {
                return self.not_learned(about, NOT_INDEXED, cx);
            }
            Err(error) => return self.not_learned(about, error.to_string(), cx),
        };
        let seeds = examples_as_seeds(&concept);
        let still_shown = self.searched(cx) == about;
        let concept = SavedConcept {
            weights: trained.weights,
            bias: trained.bias,
            example_vectors: trained.example_vectors,
            ..concept
        };
        let saved = self
            .state
            .update(cx, |state, cx| state.save_concept(concept, cx));
        if saved.is_some() && still_shown {
            self.active_concept_id = saved;
            self.seeds = seeds;
            if self.state.read(cx).shows_search() {
                self.run_concept_search(cx);
            } else {
                self.freshness = Freshness::Stale;
            }
        }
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
        self.seeds = examples_as_seeds(&concept);
        self.chosen_by_person = None;
        self.active_concept_id = Some(concept.id);
        self.scroll_to_top();
        self.run_concept_search(cx);
        cx.notify();
    }

    pub(super) fn clear_active_concept(&mut self, cx: &mut Context<Self>) {
        if self.active_concept_id.take().is_some() {
            self.seeds.clear();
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
        if let Some(concept) = self.active_concept_id.clone() {
            let lesson = Lesson::Example {
                concept,
                path,
                polarity,
            };
            self.learn(lesson, cx);
        }
    }

    fn run_concept_search(&mut self, cx: &mut Context<Self>) {
        let Some(concept) = self.active_concept(cx) else {
            self.active_concept_id = None;
            return;
        };
        self.keep_recipe(cx);
        let Some(store) = self.store.clone() else {
            return;
        };
        if self.waits_for_the_index(cx) {
            return;
        }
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
                    let found = search::concepts::score_concept_roots(
                        &store, profile, &roots, &scope, &concept, kind, options,
                    )?;
                    anyhow::Ok(Results {
                        hits: found.hits,
                        capped: found.capped,
                        indexed: found.indexed,
                        complete: true,
                        query,
                        query_vector: found.direction.map(|v| Arc::from(v.as_slice())),
                        ..Results::default()
                    })
                })
                .await;
            drop(this.update(cx, |this, cx| {
                if this.search_generation != generation {
                    return;
                }
                this.phase1_landed(outcome.map_err(|e| e.to_string()), cx);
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

    pub(super) fn is_searching(&self) -> bool {
        (self.phase1_task.is_some() && self.freshness != Freshness::Refreshing)
            || self.training.is_some()
            || self.freshness == Freshness::Held
            || self.results.semantic_pending
            || self
                .job
                .as_ref()
                .is_some_and(|job| job.has_yet_to_answer_past(&self.results))
    }

    /// Stops background thumbnail reads and any inline hover audition when
    /// leaving Stage Search while keeping the query, results, and scroll warm.
    pub(crate) fn release_audition(&mut self, paths: &[PathBuf]) {
        self.audition.release(paths);
    }

    pub(crate) fn on_hidden(&mut self, cx: &mut Context<Self>) {
        self.stop_thumbs();
        self.clear_hover_strip(None, cx);
        self.audition.stop();
    }

    pub(super) fn toggle_audition(
        &mut self,
        path: Arc<Path>,
        start_ms: u64,
        cx: &mut Context<Self>,
    ) {
        self.audition
            .toggle(path, start_ms, |this| &mut this.audition, cx);
    }

    fn hold_search(&mut self, cx: &mut Context<Self>) {
        self.stop_job();
        self.memory_fts = Arc::new(Mutex::new(search::fts::MemoryFts::new()));
        self.hold = SearchHold::Stopped;
        self.freshness = if self.has_active_query(cx) {
            Freshness::Held
        } else {
            Freshness::Stale
        };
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
            IndexEvent::IndexMoved => {
                self.read_vectors(cx);
                if self.job.is_none()
                    && self.hold != SearchHold::Stopped
                    && (self.active_concept_id.is_some() || !self.seeds.is_empty())
                {
                    self.freshness = Freshness::Stale;
                    self.refresh_if_stale(cx);
                }
            }
            IndexEvent::Reconciled(delta) => {
                self.read_vectors(cx);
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
                    self.freshness = Freshness::Stale;
                }
            }
            IndexEvent::StopSearch(barrier) => {
                self.hold_search(cx);
                for done in &self.stopping_workers {
                    barrier.register(Arc::clone(done));
                }
            }
            IndexEvent::ModelState {
                settings,
                installed,
                media_installed,
                downloading_media,
                downloading,
                hold,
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
                    self.read_vectors(cx);
                }
                let held = std::mem::replace(&mut self.hold, *hold);
                let repaired = held == SearchHold::WithoutModel && *hold == SearchHold::Free;
                let waited = *hold != SearchHold::Stopped
                    && self.phase1_task.is_none()
                    && matches!(self.freshness, Freshness::Stale | Freshness::Held);
                let changed = settings_changed || became_installed || removed || media_changed;
                if changed || repaired || waited {
                    self.stop_job();
                    if self.state.read(cx).shows_search() && self.has_active_query(cx) {
                        self.run_search(cx);
                    } else {
                        self.freshness = Freshness::Stale;
                    }
                }
                self.learn_next(cx);
                cx.notify();
            }
        }
    }

    /// Cancels in-flight query execution while keeping the persistent hybrid
    /// worker thread and in-RAM vector cache warm for the next search.
    fn cancel_active_search(&mut self) {
        self.stop_phase1();
        if let Some(job) = &mut self.job {
            job.cancel_active();
        }
    }

    fn waits_for_the_index(&mut self, cx: &mut Context<Self>) -> bool {
        let waits = self.hold == SearchHold::Stopped;
        if waits {
            self.freshness = Freshness::Held;
            cx.notify();
        }
        waits
    }

    fn stop_phase1(&mut self) {
        self.phase1_cancel.store(true, Ordering::Relaxed);
        self.phase1_ended();
    }

    fn phase1_ended(&mut self) {
        self.phase1_task = None;
        if self.freshness == Freshness::Refreshing {
            self.freshness = Freshness::Fresh;
        }
    }

    /// Cancels and drops any active hybrid search worker, keeping its completion
    /// handle until the OS thread exits so destructive removal waits for it.
    fn stop_job(&mut self) {
        self.stop_phase1();
        self.results.semantic_pending = false;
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

        let concept = self.active_concept_id.as_deref();
        let concept_deleted = concept.is_some_and(|id| {
            let saved = self.state.read(cx).concepts();
            saved.iter().all(|concept| concept.id != id)
        });
        if concept_deleted {
            self.active_concept_id = None;
        }

        let deleted_rev = self.state.read(cx).deleted_rev();
        let deleted_changed = deleted_rev != self.last_deleted_rev;
        if deleted_changed {
            self.last_deleted_rev = deleted_rev;
        }
        if !shows_search {
            if workspace_changed || concept_deleted {
                self.freshness = Freshness::Stale;
            }
            if deleted_changed && !self.results.hits.is_empty() {
                self.rebuild_visible_hits(cx);
                self.select_chosen_or_best();
                self.find_groups();
            }
            self.capture_browsed_folder(cx);
            return;
        }
        let stale = self.freshness == Freshness::Stale && self.phase1_task.is_none();
        if workspace_changed || concept_deleted || stale {
            if self.has_active_query(cx) {
                self.run_search(cx);
            } else {
                self.freshness = Freshness::Fresh;
                self.results = Results::default();
                self.visible.clear();
                self.audition.stop();
                self.selected = None;
                cx.notify();
            }
        } else if deleted_changed {
            self.rebuild_visible_hits(cx);
            self.select_chosen_or_best();
            self.find_groups();
            cx.notify();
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
        self.freshness = Freshness::Fresh;
        if clear_stale {
            self.chosen_by_person = None;
        }
        if self.active_concept_id.is_some() {
            if clear_stale {
                self.visible.clear();
                self.groups.set_found(None);
                self.selected = None;
            }
            self.run_concept_search(cx);
            return;
        }
        self.keep_recipe(cx);
        let text = self.query_text(cx);
        let seeds = self.seeds.clone();
        self.error = None;
        let query = Query {
            text,
            kind: self.kind,
            seeds,
            options: self.options,
        };
        if query.text != self.results.query.text || query.seeds != self.results.query.seeds {
            self.chosen_by_person = None;
        }
        if query.is_empty() {
            self.cancel_active_search();
            self.results = Results::default();
            self.visible.clear();
            self.groups.forget();
            self.selected = None;
            self.hovered = None;
            self.scrub = None;
            self.audition.stop();
            self.clear_hover_strip(None, cx);
            self.scroll_to_top();
            self.stop_thumbs();
            cx.notify();
            return;
        }
        if self.waits_for_the_index(cx) {
            if clear_stale {
                self.visible.clear();
                self.groups.set_found(None);
                self.selected = None;
            }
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
            || self.hold == SearchHold::WithoutModel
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
                        .map(|phase1| Results {
                            query,
                            hits: phase1.hits,
                            capped: phase1.capped,
                            unscanned_images: phase1.unscanned_images,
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
                    this.phase1_landed(outcome, cx);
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

    fn phase1_landed(&mut self, outcome: Result<Results, String>, cx: &mut Context<Self>) {
        self.phase1_ended();
        self.apply_outcome(outcome, cx);
        self.refresh_if_stale(cx);
    }

    fn refresh_if_stale(&mut self, cx: &mut Context<Self>) {
        if self.freshness == Freshness::Stale
            && self.phase1_task.is_none()
            && self.state.read(cx).shows_search()
            && self.has_active_query(cx)
        {
            self.run_search(cx);
            self.freshness = Freshness::Refreshing;
        }
    }

    fn rebuild_visible_hits(&mut self, cx: &App) {
        let state = self.state.read(cx);
        let mut sorted = self.order.sorted(&self.results.hits);
        sorted.retain(|hit| !state.is_path_deleted(&hit.path));
        self.visible = sorted;
        self.stop_a_sound_left_behind();
    }

    fn stop_a_sound_left_behind(&mut self) {
        let visible = &self.visible;
        self.audition
            .stop_unless(|playing| visible.iter().any(|hit| hit.path == playing));
    }

    fn apply_outcome(&mut self, outcome: Result<Results, String>, cx: &mut Context<Self>) {
        match outcome {
            Ok(results) => {
                self.error = None;
                if results.query != self.results.query {
                    self.groups.forget();
                    self.vectors = ResultVectors::Unread;
                    self.scroll_to_top();
                }
                self.results = results;
                self.rebuild_visible_hits(cx);
                self.select_chosen_or_best();
                self.find_groups();
                self.read_vectors(cx);
            }
            Err(error) => {
                if error != "Paused" {
                    self.error = Some(error);
                }
                self.results.semantic_pending = false;
                self.stop_a_sound_left_behind();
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
        if self.sort_by(order, cx) {
            self.keep_recipe(cx);
            cx.notify();
        }
    }

    fn sort_by(&mut self, order: Order, cx: &mut Context<Self>) -> bool {
        if self.order == order {
            return false;
        }
        self.order = order;
        self.rebuild_visible_hits(cx);
        self.select_chosen_or_best();
        self.scroll_to_top();
        self.find_groups();
        true
    }

    pub(super) fn set_grouping(&mut self, grouping: ResultGrouping, cx: &mut Context<Self>) {
        if self.groups.set_mode(grouping) {
            self.scroll_to_top();
            self.read_vectors(cx);
            self.find_groups();
            cx.notify();
        }
    }

    fn read_vectors(&mut self, cx: &mut Context<Self>) {
        let Some(store) = self
            .store
            .clone()
            .filter(|_| self.groups.mode() != ResultGrouping::None)
        else {
            self.vectors = ResultVectors::Unread;
            self.vector_task = None;
            return;
        };
        let roots = self.state.read(cx).root_folders();
        let profile = self.settings.profile;
        let results = self.visible.clone();
        self.vector_task = Some(cx.spawn(async move |this, cx| {
            let read = cx
                .background_spawn(async move { vectors_of(&results, &store, profile, &roots) })
                .await;
            let _alive = this.update(cx, |this, cx| {
                this.vector_task = None;
                let read = read.unwrap_or(ResultVectors::Unreadable);
                if !read.group_alike(&this.vectors) {
                    this.vectors = read;
                    this.find_groups();
                    cx.notify();
                }
            });
        }));
    }

    /// Finds the groups of the results on screen: a few hundred at most, so
    /// here and now.
    fn find_groups(&mut self) {
        let found = if let ResultVectors::OfIndexed(vectors) = &self.vectors {
            let paths: Vec<PathBuf> = self.visible.iter().map(|h| h.path.clone()).collect();
            Arrangement::find(self.groups.mode(), &paths, vectors)
        } else {
            None
        };
        self.groups.set_found(found);
    }

    fn select_chosen_or_best(&mut self) {
        let chosen = self.chosen_by_person.as_ref();
        self.selected = chosen
            .and_then(|path| self.visible.iter().position(|hit| hit.path == *path))
            .or_else(|| (!self.visible.is_empty()).then_some(0));
    }

    fn choose(&mut self, index: usize) {
        self.selected = Some(index);
        self.chosen_by_person = self.visible.get(index).map(|hit| hit.path.clone());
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
        self.choose(index);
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
            let ix = self
                .selected_drawn()
                .or_else(|| {
                    self.groups
                        .layout()
                        .and_then(|layout| layout.slots.first().map(|slot| slot.item))
                })
                .unwrap_or(0)
                .min(self.visible.len() - 1);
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
            if let Some(first) = self.selected {
                self.choose(first);
            }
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
        } else if self.active_concept_id.is_some() {
            self.clear_active_concept(cx);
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
        self.choose(to);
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

    fn clear_hover_strip(&mut self, mut window: Option<&mut Window>, cx: &mut App) {
        self.hover_strip_load = None;
        if let Some((_, frames)) = self.hover_strip.take() {
            for image in frames {
                cx.drop_image(image, window.as_deref_mut());
            }
        }
    }

    fn load_hover_strip(&mut self, path: Arc<Path>, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .hover_strip
            .as_ref()
            .is_some_and(|(held, _)| *held == path)
            || self
                .hover_strip_load
                .as_ref()
                .is_some_and(|(held, _)| *held == path)
        {
            return;
        }
        self.clear_hover_strip(Some(window), cx);
        let fit = self.grid.map_or((320, 240), |g| g.thumbnail_box());
        let disk_cache = self.disk_cache.clone();
        let read_path = Arc::clone(&path);
        let key = Arc::clone(&path);
        let stop = Arc::new(AtomicBool::new(false));
        let read_stop = Arc::clone(&stop);
        let task = cx.spawn_in(window, async move |this, cx| {
            let strip = cx
                .background_spawn(async move {
                    let stamp = super::load::stamp(&read_path)?;
                    crate::video::video_contact_strip_cached(
                        &read_path,
                        stamp,
                        fit,
                        disk_cache.as_deref(),
                        &read_stop,
                    )
                })
                .await;
            this.update_in(cx, |this, window, cx| {
                let matches = this
                    .hover_strip_load
                    .as_ref()
                    .is_some_and(|(held, _)| *held == path);
                if matches {
                    this.hover_strip_load = None;
                    if let Some(strip) = strip
                        && strip.frames.len() > 1
                    {
                        this.hover_strip = Some((path, strip.frames));
                        cx.notify();
                    }
                } else if let Some(strip) = strip {
                    for image in strip.frames {
                        cx.drop_image(image, Some(window));
                    }
                }
            })
        });
        self.hover_strip_load = Some((key, Load { _task: task, stop }));
    }

    fn set_hover(
        &mut self,
        index: usize,
        hovered: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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
        if hovered
            && let Some(hit) = self.visible.get(index)
            && hit.is_video()
            && hit.path.is_absolute()
        {
            let path: Arc<Path> = hit.path.as_path().into();
            self.load_hover_strip(path, window, cx);
        } else if next != self.hovered {
            self.clear_hover_strip(Some(window), cx);
        }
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

fn examples_as_seeds(concept: &SavedConcept) -> Vec<SeedTerm> {
    let of = |paths: &[PathBuf], polarity| {
        let seeds = paths
            .iter()
            .map(|path| SeedTerm::file(path.clone(), polarity));
        seeds.collect::<Vec<_>>()
    };
    let mut examples = of(&concept.positives, SeedPolarity::Positive);
    examples.extend(of(&concept.negatives, SeedPolarity::Negative));
    examples
}

fn has_vector(
    store: &Path,
    profile: crate::ModelProfile,
    roots: &[PathBuf],
    path: &Path,
) -> anyhow::Result<bool> {
    for root in roots.iter().filter(|root| path.starts_with(root)) {
        let slab = slab_cache::get_or_load(store, profile, root)?;
        let slab = slab.read().unwrap_or_else(PoisonError::into_inner);
        if slab.centroid_for(path).is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

fn vectors_of(
    results: &[Hit],
    store: &Path,
    profile: crate::ModelProfile,
    roots: &[PathBuf],
) -> anyhow::Result<ResultVectors> {
    let mut vectors = HashMap::with_capacity(results.len());
    let mut any_indexed = false;
    for root in roots {
        let slab = slab_cache::get_or_load(store, profile, root)?;
        let slab = slab.read().unwrap_or_else(PoisonError::into_inner);
        any_indexed |= !slab.is_empty();
        for hit in results.iter().filter(|hit| hit.path.starts_with(root)) {
            if let Some(centroid) = slab.centroid_for(&hit.path) {
                let item = CentroidItem {
                    path: hit.path.clone(),
                    kind: hit.kind,
                    size: hit.size,
                    modified: hit.modified,
                    centroid,
                };
                vectors.insert(hit.path.clone(), item);
            }
        }
    }
    Ok(if any_indexed {
        ResultVectors::OfIndexed(vectors)
    } else {
        ResultVectors::NothingIndexed
    })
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
    use std::sync::mpsc;

    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        AnyWindowHandle, App, AppContext as _, ClipboardEntry, ClipboardItem, Context, ElementId,
        Entity, ExternalPaths, Role, TestAppContext,
    };

    use crate::stage::grouping::ResultGrouping;
    use crate::state::{AppState, DeleteVerb};
    use crate::testing::{Indexed, along, press_and_release};
    use crate::{AppView, FolderLayout, Session, StageView};

    #[test]
    fn reused_worker_ignores_late_replies_for_previous_query_and_modality() {
        use super::{KindFilter, Query, Results, SearchJob};

        let (commands, _rx) = mpsc::channel();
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
        cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_image(&clip_img)));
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
        let search_entity =
            cx.read_entity(&view, |v, cx| v.stage_entity().read(cx).search().clone());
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
    fn a_result_deleted_while_another_is_open_leaves_the_groups_and_the_selection_right(
        cx: &mut TestAppContext,
    ) {
        let (_dirs, handle, search) = beach_search(cx);
        search.update(cx, |s, cx| s.set_grouping(ResultGrouping::Stacks, cx));
        cx.run_until_parked();
        let (state, opened, gone) = search.update(cx, |s, cx| {
            let last = s.visible.len() - 1;
            s.open_hit(last, false, cx);
            let gone = s.visible[0].path.clone();
            (s.state.clone(), names_of(s).swap_remove(last), gone)
        });
        cx.run_until_parked();
        state.update(cx, |state, cx| {
            assert!(!state.shows_search());
            state.begin_optimistic_delete(vec![gone], DeleteVerb::Trash, cx);
        });
        cx.run_until_parked();
        state.update(cx, AppState::go_back);
        cx.update_window(handle, |_, w, cx| w.render_frame(cx))
            .unwrap();
        cx.read_entity(&search, |s, cx| {
            assert!(s.state.read(cx).shows_search());
            let names = names_of(s);
            assert_eq!(s.selected.map(|ix| &names[ix]), Some(&opened));
            let slots = s.groups.layout().unwrap().slots.iter();
            let mut drawn: Vec<_> = slots.map(|slot| names.get(slot.item).cloned()).collect();
            drawn.sort();
            let tiles = ["beach_burst_1.jpg", "beach_studio_notes.txt"];
            assert_eq!(drawn, tiles.map(|name| Some(name.to_owned())));
        });
    }

    #[gpui_kit::test]
    fn a_result_no_folder_lists_has_file_commands_in_the_trees_order(cx: &mut TestAppContext) {
        let (_dirs, handle, search) = beach_search(cx);
        search.update(cx, |s, cx| s.apply_outcome(Ok(answer(s, &["a.txt"])), cx));
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.right_click(("search-hit", 0usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            let items = w.within("popup-menu").find_all_by_role(Role::MenuItem);
            let labels: Vec<_> = items.iter().filter_map(|item| item.label()).collect();
            let commands = ["Cut", "Copy", "Move to…", "Rename…", "Move to Trash"];
            assert_eq!(labels[4..9], commands, "{labels:?}");
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn one_image_not_scanned_is_counted_in_the_singular(cx: &mut TestAppContext) {
        let (_dirs, handle, search) = beach_search(cx);
        let mut status = |unscanned: usize| {
            search.update(cx, |s, cx| {
                s.results.unscanned_images = unscanned;
                cx.notify();
            });
            cx.update_window(handle, |_, w, cx| {
                w.render_frame(cx);
                w.find("search-status").label().unwrap().to_owned()
            })
            .unwrap()
        };
        let one = status(1);
        assert!(one.ends_with(" · 1 image not scanned"), "{one}");
        let two = status(2);
        assert!(two.ends_with(" · 2 images not scanned"), "{two}");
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

    fn press_on_control(
        cx: &mut TestAppContext,
        handle: AnyWindowHandle,
        search: &Entity<super::StageSearch>,
        nth: usize,
        key: &'static str,
    ) {
        cx.update_window(handle, |_, w, cx| {
            w.focus(&search.read(cx).focus_handle.clone(), cx);
            w.render_frame(cx);
            for _ in 0..nth {
                w.focus_next(cx);
            }
        })
        .unwrap();
        press_and_release(cx, handle, key);
    }

    #[gpui_kit::test]
    fn a_key_on_a_header_or_a_badge_acts_once(cx: &mut TestAppContext) {
        const BADGE_AFTER_STEERING: usize = 4;
        let (_dirs, handle, search) = beach_search(cx);
        cx.update(App::clear_key_bindings);
        search.update(cx, |s, cx| s.set_grouping(ResultGrouping::Stacks, cx));
        cx.update_window(handle, |_, w, cx| {
            search.update(cx, |s, cx| s.focus_results(w, cx));
        })
        .unwrap();
        cx.run_until_parked();
        for (key, slots) in [("enter", 5), ("space", 3)] {
            press_on_control(cx, handle, &search, BADGE_AFTER_STEERING, key);
            let shown = cx.read_entity(&search, |s, _| s.groups.layout().unwrap().slots.len());
            assert_eq!(shown, slots, "{key}");
        }
        search.update(cx, |s, cx| s.set_grouping(ResultGrouping::Topics, cx));
        cx.run_until_parked();
        for (key, closes) in [("enter", true), ("space", false)] {
            press_on_control(cx, handle, &search, 1, key);
            let closed = cx.read_entity(&search, |s, _| s.groups.topic(0).unwrap().1);
            assert_eq!(closed, closes, "{key}");
        }
    }

    #[gpui_kit::test]
    fn stage_search_similarity_stacks_and_topic_grouping(cx: &mut TestAppContext) {
        let (_dirs, handle, search_entity) = beach_search(cx);

        // The same search asked for again, of a worker that has answered it,
        // keeps its results on screen.
        let (commands, _worker) = mpsc::channel();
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

    struct Trained {
        files: Indexed,
        concept: String,
        handle: AnyWindowHandle,
        view: Entity<AppView>,
        search: Entity<super::StageSearch>,
    }

    impl Trained {
        fn open(cx: &mut TestAppContext) -> Self {
            let files = Indexed::new(&[
                ("pos_a.txt", along(0, 1, 1.0)),
                ("pos_b.txt", along(0, 1, 0.96)),
                ("cand.txt", along(0, 2, 0.92)),
                ("neg.txt", along(3, 4, 1.0)),
            ]);
            let (handle, view) = files.open(cx, FolderLayout::Gallery);
            let search = cx.read_entity(&view, |v, cx| v.stage_entity().read(cx).search().clone());
            let mut trained = Self {
                files,
                concept: String::new(),
                handle,
                view,
                search,
            };
            trained.similar_to(cx, &["pos_a.txt", "pos_b.txt"]);
            trained
                .search
                .update(cx, super::StageSearch::save_current_concept);
            cx.run_until_parked();
            trained.concept = trained.state(cx, |s, _| s.concepts()[0].id.clone());
            trained
        }

        fn state<R>(
            &self,
            cx: &mut TestAppContext,
            act: impl FnOnce(&mut AppState, &mut Context<AppState>) -> R,
        ) -> R {
            let state = cx.read_entity(&self.view, |v, _| v.state().clone());
            let result = state.update(cx, act);
            cx.run_until_parked();
            result
        }

        fn similar_to(&self, cx: &mut TestAppContext, names: &[&str]) {
            let seeds = names.iter().map(|name| self.files.root.join(name));
            let seeds = seeds.map(super::SeedTerm::positive_file).collect();
            self.state(cx, |s, cx| s.find_similar_with_seeds(seeds, cx));
        }

        fn open_concept(&self, cx: &mut TestAppContext) {
            self.state(cx, |s, cx| s.open_concept(&self.concept, cx));
        }

        fn label(&self, cx: &mut TestAppContext, id: impl Into<ElementId>) -> Option<String> {
            let id = id.into();
            cx.update_window(self.handle, |_, w, cx| {
                w.render_frame(cx);
                w.try_find(id)
                    .map(|found| found.label().unwrap_or_default().to_owned())
            })
            .unwrap()
        }

        fn names(&self, cx: &mut TestAppContext) -> Vec<String> {
            cx.read_entity(&self.search, |s, _| names_of(s))
        }

        fn index_event(&self, cx: &mut TestAppContext, event: &super::IndexEvent) {
            self.search
                .update(cx, |s, cx| s.handle_index_event(event, cx));
        }
    }

    fn names_of(search: &super::StageSearch) -> Vec<String> {
        let names = search.visible.iter().map(|hit| hit.path.file_name());
        names
            .map(|name| name.unwrap().to_string_lossy().into_owned())
            .collect()
    }

    #[gpui_kit::test]
    fn back_from_a_concept_shows_the_search_before_it(cx: &mut TestAppContext) {
        let trained = Trained::open(cx);
        trained.similar_to(cx, &["cand.txt"]);
        trained.open_concept(cx);
        assert!(trained.label(cx, "search-concept-chip").is_some());
        cx.update_window(trained.handle, |_, w, cx| {
            w.dispatch_action(Box::new(crate::keys::GoBack), cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(trained.label(cx, "search-concept-chip"), None);
        assert_eq!(
            trained.label(cx, "search-seed-chip").as_deref(),
            Some("Similar to: cand.txt")
        );
        assert!(!trained.names(cx).contains(&"cand.txt".to_owned()));
    }

    #[gpui_kit::test]
    fn escape_leaves_a_concept_in_one_step(cx: &mut TestAppContext) {
        let trained = Trained::open(cx);
        trained.open_concept(cx);
        cx.update_window(trained.handle, |_, w, cx| {
            trained.search.update(cx, |s, cx| s.focus_input(w, cx));
            w.render_frame(cx);
            w.press("escape", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(trained.label(cx, "search-concept-chip"), None);
        assert!(trained.label(cx, "search-idle").is_some());
    }

    #[gpui_kit::test]
    fn deleting_the_concept_on_screen_searches_by_its_examples(cx: &mut TestAppContext) {
        let trained = Trained::open(cx);
        trained.open_concept(cx);
        trained.state(cx, |s, cx| s.delete_concept(&trained.concept, cx));
        assert_eq!(
            trained.label(cx, "search-seed-chip").as_deref(),
            Some("More like: pos_a.txt")
        );
        assert_eq!(trained.names(cx), ["cand.txt"]);
        trained.search.update(cx, |s, cx| {
            s.set_kind(super::KindFilter::Text, cx);
        });
        cx.run_until_parked();
        assert_eq!(trained.names(cx), ["cand.txt"]);
    }

    #[gpui_kit::test]
    fn refining_a_concept_adds_an_indexed_example_and_no_other(cx: &mut TestAppContext) {
        let trained = Trained::open(cx);
        trained.open_concept(cx);
        let concept = |cx: &mut TestAppContext| trained.state(cx, |s, _| s.concepts()[0].clone());
        let refine = |cx: &mut TestAppContext, name: &str, polarity| {
            let path = trained.files.root.join(name);
            trained
                .search
                .update(cx, |s, cx| s.steer_file_seed(path, polarity, cx));
            cx.run_until_parked();
        };
        let first = concept(cx);
        refine(cx, "neg.txt", super::SeedPolarity::Negative);
        let refined = concept(cx);
        assert_eq!(refined.negatives, [trained.files.root.join("neg.txt")]);
        assert_ne!(refined.weights, first.weights);
        assert_eq!(
            trained.label(cx, "search-concept-chip").as_deref(),
            Some("Concept: pos_a (+2 / −1)")
        );

        std::fs::write(trained.files.root.join("unindexed.txt"), "x").unwrap();
        refine(cx, "unindexed.txt", super::SeedPolarity::Positive);
        assert_eq!(concept(cx), refined);
        assert_eq!(
            trained.label(cx, "search-status").as_deref(),
            Some("Index example files before training a concept")
        );
        let seeds = cx.read_entity(&trained.search, |s, _| s.seeds.len());
        assert_eq!(seeds, 3, "the search is by the examples kept");
    }

    #[gpui_kit::test]
    fn a_concept_shows_files_as_they_are_indexed(cx: &mut TestAppContext) {
        let trained = Trained::open(cx);
        trained.open_concept(cx);
        assert!(!trained.names(cx).contains(&"late.txt".to_owned()));
        trained.files.add(&[("late.txt", along(0, 1, 0.99))]);
        trained.index_event(cx, &super::IndexEvent::IndexMoved);
        cx.read_entity(&trained.search, |s, _| {
            assert!(!s.visible.is_empty(), "the results stay meanwhile");
            assert!(!s.is_searching(), "and nothing says to wait");
        });
        cx.run_until_parked();
        assert!(trained.names(cx).contains(&"late.txt".to_owned()));
    }

    #[gpui_kit::test]
    fn only_what_can_be_pinned_offers_to_be(cx: &mut TestAppContext) {
        let trained = Trained::open(cx);
        trained.similar_to(cx, &["cand.txt"]);
        assert!(trained.label(cx, "search-pin-view").is_some());
        trained.open_concept(cx);
        assert_eq!(trained.label(cx, "search-pin-view"), None);
        let crop = super::SeedTerm::clipboard_image(vec![1, 2, 3]);
        trained.state(cx, |s, cx| s.find_similar_with_seeds(vec![crop], cx));
        assert!(trained.label(cx, "search-seed-chip").is_some());
        assert_eq!(trained.label(cx, "search-pin-view"), None);
    }

    fn go_back(trained: &Trained, cx: &mut TestAppContext) {
        cx.update_window(trained.handle, |_, w, cx| {
            w.dispatch_action(Box::new(crate::keys::GoBack), cx);
        })
        .unwrap();
        cx.run_until_parked();
    }

    #[gpui_kit::test]
    fn back_brings_back_the_whole_search_that_was_left(cx: &mut TestAppContext) {
        let trained = Trained::open(cx);
        let text = |cx: &mut TestAppContext| {
            cx.read_entity(&trained.search, |s, cx| (s.query_text(cx), s.kind))
        };
        cx.update_window(trained.handle, |_, w, cx| {
            trained.search.update(cx, |s, cx| {
                s.clear_search(w, cx);
                s.set_query_for_test("cand", w, cx);
                s.set_kind(super::KindFilter::Text, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        trained.similar_to(cx, &["pos_a.txt"]);
        assert_eq!(text(cx), (String::new(), super::KindFilter::All));
        go_back(&trained, cx);
        assert_eq!(text(cx), ("cand".to_owned(), super::KindFilter::Text));
        assert_eq!(trained.label(cx, "search-seed-chip"), None);
        assert_eq!(trained.names(cx), ["cand.txt"]);

        for (query, kind) in [
            ("pos", super::KindFilter::Text),
            ("neg", super::KindFilter::All),
        ] {
            let view = crate::persist::SavedSmartView {
                name: query.to_owned(),
                query: query.to_owned(),
                kind,
                ..Default::default()
            };
            trained.state(cx, |s, cx| {
                s.pin_smart_view(view, cx);
                let id = s.smart_views().last().unwrap().id.clone();
                s.open_smart_view(&id, cx);
            });
        }
        go_back(&trained, cx);
        assert_eq!(text(cx), ("pos".to_owned(), super::KindFilter::Text));

        trained.open_concept(cx);
        trained.similar_to(cx, &["cand.txt"]);
        go_back(&trained, cx);
        assert!(trained.label(cx, "search-concept-chip").is_some());
    }

    impl Trained {
        fn refine(&self, cx: &mut TestAppContext, name: &str, polarity: super::SeedPolarity) {
            let path = self.files.root.join(name);
            self.search
                .update(cx, |s, cx| s.steer_file_seed(path, polarity, cx));
        }

        fn said(&self, cx: &mut TestAppContext) -> Option<String> {
            let said = self.search.read_with(cx, super::StageSearch::search_error);
            said.as_ref().map(ToString::to_string)
        }

        fn saved(&self, cx: &mut TestAppContext) -> Vec<crate::persist::SavedConcept> {
            let state = cx.read_entity(&self.view, |v, _| v.state().clone());
            cx.read_entity(&state, |s, _| s.concepts().to_vec())
        }
    }

    #[gpui_kit::test]
    fn a_concept_learns_every_example_whatever_happens_meanwhile(cx: &mut TestAppContext) {
        let trained = Trained::open(cx);
        let state = cx.read_entity(&trained.view, |v, _| v.state().clone());
        trained.open_concept(cx);
        trained.refine(cx, "cand.txt", super::SeedPolarity::Positive);
        trained.refine(cx, "neg.txt", super::SeedPolarity::Negative);
        state.update(cx, |s, cx| s.rename_concept(&trained.concept, "Kept", cx));
        let ended = crate::search::library::ReconcileDelta::Pruned(Vec::new());
        trained.index_event(cx, &super::IndexEvent::Reconciled(ended));
        cx.run_until_parked();
        let saved = trained.saved(cx);
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].name, "Kept");
        assert_eq!(
            saved[0].positives,
            ["pos_a.txt", "pos_b.txt", "cand.txt"].map(|name| trained.files.root.join(name))
        );
        assert_eq!(saved[0].negatives, [trained.files.root.join("neg.txt")]);
    }

    #[gpui_kit::test]
    fn a_concept_deleted_while_it_learns_stays_deleted(cx: &mut TestAppContext) {
        let trained = Trained::open(cx);
        trained.open_concept(cx);
        trained.refine(cx, "neg.txt", super::SeedPolarity::Negative);
        trained.state(cx, |s, cx| {
            s.close_search(cx);
            s.delete_concept(&trained.concept, cx);
        });
        assert_eq!(trained.saved(cx), []);
    }

    #[gpui_kit::test]
    fn pasting_an_example_leaves_the_concept_as_typing_does(cx: &mut TestAppContext) {
        let trained = Trained::open(cx);
        trained.open_concept(cx);
        cx.write_to_clipboard(ClipboardItem {
            entries: vec![ClipboardEntry::ExternalPaths(ExternalPaths(
                [trained.files.root.join("neg.txt")].into_iter().collect(),
            ))],
        });
        cx.update_window(trained.handle, |_, w, cx| {
            trained
                .search
                .update(cx, |s, cx| assert!(s.paste_clipboard_seed(w, cx)));
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(trained.label(cx, "search-concept-chip"), None);
        assert!(trained.label(cx, "search-seed-chip").is_some());
    }

    #[gpui_kit::test]
    fn a_result_heard_is_stopped_when_it_leaves_the_results(cx: &mut TestAppContext) {
        let (_dir, _store, handle, view) = open_seeded_similar_workspace(cx);
        let search = cx.read_entity(&view, |v, cx| v.stage_entity().read(cx).search().clone());
        for cleared in [false, true] {
            trigger_find_similar_from_audio_stage(cx, handle, &view);
            let sound = search.update(cx, |s, cx| {
                let sound: super::Arc<std::path::Path> = s.visible[0].path.as_path().into();
                s.toggle_audition(super::Arc::clone(&sound), 0, cx);
                sound
            });
            cx.executor().advance_clock(std::time::Duration::ZERO);
            cx.run_until_parked();
            let heard = |cx: &mut TestAppContext| {
                cx.read_entity(&search, |s, _| s.audio_engine.is_playing_path(&sound))
            };
            assert!(heard(cx));
            cx.update_window(handle, |_, w, cx| {
                search.update(cx, |s, cx| {
                    if cleared {
                        s.clear_search(w, cx);
                    } else {
                        s.set_kind(super::KindFilter::Images, cx);
                    }
                });
            })
            .unwrap();
            cx.run_until_parked();
            assert!(!heard(cx), "cleared: {cleared}");
        }
    }

    fn model_state(hold: super::SearchHold) -> super::IndexEvent {
        super::IndexEvent::ModelState {
            settings: crate::search::SearchSettings::default(),
            installed: true,
            media_installed: false,
            downloading_media: false,
            downloading: None,
            hold,
        }
    }

    #[gpui_kit::test]
    fn a_search_keeps_off_the_model_until_it_is_repaired(cx: &mut TestAppContext) {
        use super::SearchHold;

        let (_dirs, _handle, search) = beach_search(cx);
        let state = cx.read_entity(&search, |s, _| s.state.clone());
        let stop =
            || super::IndexEvent::StopSearch(crate::explorer_panel::WorkerBarrier::default());
        search.update(cx, |s, cx| {
            s.banner.core = super::BannerState::Installed;
            s.settings = crate::search::SearchSettings::default();
            s.handle_index_event(&stop(), cx);
            assert!(s.is_searching(), "it says that there is more to come");
        });
        state.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        cx.read_entity(&search, |s, _| {
            assert!(s.job.is_none(), "a removal waits for the model to be free");
            assert!(s.is_searching());
        });
        search.update(cx, |s, cx| {
            s.handle_index_event(&model_state(SearchHold::WithoutModel), cx);
        });
        cx.run_until_parked();
        state.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        cx.read_entity(&search, |s, _| {
            assert!(s.job.is_none(), "names and words are found meanwhile");
            assert!(!s.visible.is_empty() && !s.is_searching());
        });
        cx.executor().allow_parking();
        search.update(cx, |s, cx| {
            s.handle_index_event(&model_state(SearchHold::Free), cx);
            assert!(s.job.is_some(), "then the meaning too");
            s.stop_job();
        });
    }

    fn silent_worker(
        search: &super::StageSearch,
        cx: &App,
    ) -> (
        super::SearchJob,
        mpsc::Receiver<crate::search::library::Read>,
    ) {
        let (commands, asked) = mpsc::channel();
        let state = search.state.read(cx);
        let job = super::SearchJob {
            commands,
            stop: super::Arc::default(),
            epoch: super::Arc::default(),
            done: super::Arc::default(),
            query: search.results.query.clone(),
            roots: state.root_folders(),
            scope: search.scope.clone(),
            tree_generation: state.staged().0,
        };
        (job, asked)
    }

    #[gpui_kit::test]
    fn a_concept_that_cannot_be_trained_leaves_search_working(cx: &mut TestAppContext) {
        let trained = Trained::open(cx);
        std::fs::write(trained.files.root.join("unindexed.txt"), "x").unwrap();
        trained.similar_to(cx, &["unindexed.txt"]);
        let (_asked, asked_by) = trained.search.update(cx, |s, cx| {
            let (job, asked) = silent_worker(s, cx);
            s.job = Some(job);
            let asked_by = s.search_generation;
            s.save_current_concept(cx);
            (asked, asked_by)
        });
        cx.run_until_parked();
        cx.read_entity(&trained.search, |s, _| {
            assert!(s.job.is_some(), "the search goes on");
            assert_eq!(s.search_generation, asked_by, "and its answers are taken");
            assert!(!s.is_searching());
        });
        assert_eq!(trained.said(cx).as_deref(), Some(super::NOT_INDEXED));
        trained.search.update(cx, |s, cx| {
            let answer = s.results.clone();
            s.apply_outcome(Ok(answer), cx);
        });
        assert_eq!(trained.said(cx).as_deref(), Some(super::NOT_INDEXED));
        trained.similar_to(cx, &["cand.txt"]);
        assert_eq!(trained.said(cx), None, "another search");
    }

    #[gpui_kit::test]
    fn an_example_that_cannot_be_learned_is_told_of_whatever_the_next_does(
        cx: &mut TestAppContext,
    ) {
        let trained = Trained::open(cx);
        std::fs::write(trained.files.root.join("unindexed.txt"), "x").unwrap();
        trained.open_concept(cx);
        trained.refine(cx, "unindexed.txt", super::SeedPolarity::Positive);
        trained.refine(cx, "neg.txt", super::SeedPolarity::Negative);
        cx.run_until_parked();
        let neg = trained.files.root.join("neg.txt");
        assert_eq!(trained.saved(cx)[0].negatives, [neg]);
        assert_eq!(trained.said(cx).as_deref(), Some(super::NOT_INDEXED));

        trained.refine(cx, "pos_b.txt", super::SeedPolarity::Negative);
        cx.run_until_parked();
        assert_eq!(trained.said(cx), None, "asked again");
        let saved = trained.saved(cx);
        trained.refine(cx, "pos_a.txt", super::SeedPolarity::Negative);
        cx.run_until_parked();
        assert_eq!(trained.saved(cx), saved, "it needs one to look for");
        assert!(trained.said(cx).is_some());
    }

    #[gpui_kit::test]
    fn a_concept_learned_after_the_person_typed_on_does_not_take_over(cx: &mut TestAppContext) {
        let trained = Trained::open(cx);
        trained.similar_to(cx, &["cand.txt"]);
        cx.update_window(trained.handle, |_, w, cx| {
            trained.search.update(cx, |s, cx| {
                s.save_current_concept(cx);
                s.set_query_for_test("neg", w, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(trained.saved(cx).len(), 2);
        assert_eq!(trained.label(cx, "search-concept-chip"), None);
        let shown = trained.search.read_with(cx, |s, _| s.results.query.clone());
        assert_eq!(shown.text, "neg");
    }

    #[gpui_kit::test]
    fn a_concept_that_fails_after_the_person_typed_on_is_told_of_where_it_was_asked(
        cx: &mut TestAppContext,
    ) {
        let trained = Trained::open(cx);
        std::fs::write(trained.files.root.join("unindexed.txt"), "x").unwrap();
        trained.similar_to(cx, &["unindexed.txt"]);
        let asked = trained.search.read_with(cx, super::StageSearch::recipe);
        cx.update_window(trained.handle, |_, w, cx| {
            trained.search.update(cx, |s, cx| {
                s.save_current_concept(cx);
                s.set_query_for_test("neg", w, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(trained.said(cx), None, "another search");
        cx.update_window(trained.handle, |_, w, cx| {
            trained.search.update(cx, |s, cx| s.restore(asked, w, cx));
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(trained.said(cx).as_deref(), Some(super::NOT_INDEXED));
    }

    #[gpui_kit::test]
    fn back_sorts_the_rows_as_its_order_says(cx: &mut TestAppContext) {
        let trained = Trained::open(cx);
        trained.similar_to(cx, &["pos_a.txt"]);
        let by_relevance = trained.names(cx);
        cx.update_window(trained.handle, |_, w, cx| {
            trained.search.update(cx, |s, cx| {
                let (job, _asked) = silent_worker(s, cx);
                s.job = Some(job);
                s.banner.core = super::BannerState::Installed;
                let left = s.recipe(cx);
                s.set_order(super::Order::Name, cx);
                assert_ne!(names_of(s), by_relevance);
                s.restore(left, w, cx);
                assert_eq!(names_of(s), by_relevance);
                s.stop_job();
            });
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn an_exact_search_still_to_be_answered_is_under_way(cx: &mut TestAppContext) {
        let (_dirs, handle, search) = beach_search(cx);
        let _asked = search.update(cx, |s, cx| {
            s.set_mode(super::SearchMode::Exact, cx);
            s.phase1_task = None;
            let (job, asked) = silent_worker(s, cx);
            s.banner.core = super::BannerState::Installed;
            s.job = Some(job);
            s.set_kind(super::KindFilter::Images, cx);
            assert!(s.is_searching());
            asked
        });
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.find("search-skeleton").visible());
            assert!(w.try_find("search-empty").is_none());
            assert_eq!(w.find("search-status").label(), Some("Searching…"));
        })
        .unwrap();
    }

    fn answer(search: &super::StageSearch, names: &[&str]) -> super::Results {
        let root = std::path::absolute("/found").unwrap();
        let hits = names.iter().map(|name| super::Hit {
            path: root.join(name),
            ..search.visible[0].clone()
        });
        super::Results {
            query: search.results.query.clone(),
            hits: hits.collect(),
            ..super::Results::default()
        }
    }

    #[gpui_kit::test]
    fn better_results_take_the_selection_unless_the_person_moved_it(cx: &mut TestAppContext) {
        let (_dirs, _handle, search) = beach_search(cx);
        search.update(cx, |s, cx| {
            s.apply_outcome(Ok(answer(s, &["a"])), cx);
            s.apply_outcome(Ok(answer(s, &["b", "a"])), cx);
            assert_eq!(s.selected, Some(0), "nobody chose a");
            s.move_selection(super::TileMotion::Next, cx);
            s.apply_outcome(Ok(answer(s, &["c", "b", "a"])), cx);
            assert_eq!(s.selected, Some(2), "somebody chose a");
            s.apply_outcome(Ok(answer(s, &["c", "b"])), cx);
            assert_eq!(s.selected, Some(0));
            s.apply_outcome(Ok(answer(s, &["d", "c"])), cx);
            assert_eq!(s.selected, Some(0), "nobody chose c");
        });
    }

    #[gpui_kit::test]
    fn typing_on_lets_the_selection_go(cx: &mut TestAppContext) {
        let (_dirs, handle, search) = beach_search(cx);
        search.update(cx, |s, cx| {
            let last_of_burst = names_of(s)
                .iter()
                .position(|name| name == "beach_burst_3.jpg");
            for _ in 0..last_of_burst.unwrap() {
                s.move_selection(super::TileMotion::Next, cx);
            }
            assert_eq!(s.selected, last_of_burst);
        });
        let mut type_in = |text: &str| {
            cx.update_window(handle, |_, w, cx| {
                search.update(cx, |s, cx| s.focus_input(w, cx));
                w.render_frame(cx);
                w.press("right", cx);
                w.input(text, cx);
            })
            .unwrap();
            cx.run_until_parked();
            cx.read_entity(&search, |s, _| (names_of(s).swap_remove(0), s.selected))
        };
        let (best, selected) = type_in("_burst");
        assert_eq!((best.as_str(), selected), ("beach_burst_1.jpg", Some(0)));
    }

    #[gpui_kit::test]
    fn another_tab_scope_or_query_starts_at_the_best_result(cx: &mut TestAppContext) {
        let (_dirs, handle, search) = beach_search(cx);
        let at_the_end = |cx: &mut TestAppContext| {
            search.update(cx, |s, cx| {
                s.move_selection(super::TileMotion::Last, cx);
                assert!(s.selected > Some(0));
                s.selected
            })
        };
        let selected = |cx: &mut TestAppContext| {
            cx.run_until_parked();
            cx.read_entity(&search, |s, _| (s.visible.len() > 1, s.selected))
        };
        let last = at_the_end(cx);
        search.update(cx, |s, cx| s.set_kind(explorer::KindFilter::Images, cx));
        assert_eq!(selected(cx), (true, Some(0)));
        search.update(cx, |s, cx| s.set_kind(explorer::KindFilter::All, cx));
        assert_eq!(selected(cx), (true, Some(0)));

        assert_eq!(at_the_end(cx), last);
        let scrolled = cx.read_entity(&search, |s, _| s.scroll.clone());
        cx.update_window(handle, |_, w, cx| {
            search.update(cx, |s, cx| s.focus_input(w, cx));
            w.render_frame(cx);
            w.press("right", cx);
            w.input("_", cx);
        })
        .unwrap();
        assert_eq!(selected(cx), (true, Some(0)));
        let handles = cx.read_entity(&search, |s, _| {
            [&scrolled, &s.scroll].map(|scroll| std::rc::Rc::as_ptr(&scroll.0))
        });
        assert_ne!(
            handles[0], handles[1],
            "the list is where it was scrolled to"
        );
    }

    #[gpui_kit::test]
    fn results_are_grouped_by_vectors_of_their_own_or_not_yet(cx: &mut TestAppContext) {
        let (_dirs, _handle, search) = beach_search(cx);
        search.update(cx, |s, cx| s.set_grouping(ResultGrouping::Topics, cx));
        cx.run_until_parked();
        search.update(cx, |s, cx| {
            assert!(s.groups.found().is_some());
            let mut other = answer(s, &["new"]);
            other.query.text = "another".to_owned();
            s.apply_outcome(Ok(other), cx);
            assert!(s.groups.found().is_none());
        });
    }

    #[gpui_kit::test]
    fn resetting_the_filters_lets_go_of_the_grouping_and_its_message(cx: &mut TestAppContext) {
        let (_dirs, _handle, search) = beach_search(cx);
        search.update(cx, |s, cx| s.set_grouping(ResultGrouping::Topics, cx));
        cx.run_until_parked();
        search.update(cx, |s, cx| {
            s.vectors = super::ResultVectors::NothingIndexed;
            s.reset_filters(cx);
            assert!(matches!(s.vectors, super::ResultVectors::Unread));
        });
    }

    #[gpui_kit::test]
    fn grouping_reads_the_vectors_of_the_results_alone(cx: &mut TestAppContext) {
        let trained = Trained::open(cx);
        trained.similar_to(cx, &["pos_a.txt"]);
        assert_eq!(trained.names(cx), ["pos_b.txt", "cand.txt"]);
        trained.search.update(cx, |s, cx| {
            s.set_grouping(ResultGrouping::Stacks, cx);
        });
        cx.run_until_parked();
        cx.read_entity(&trained.search, |s, _| {
            let super::ResultVectors::OfIndexed(vectors) = &s.vectors else {
                panic!("the vectors are read");
            };
            assert_eq!(vectors.len(), 2);
        });

        let reading = |cx: &mut TestAppContext| {
            cx.read_entity(&trained.search, |s, _| s.vector_task.is_some())
        };
        for _ in 0..3 {
            trained.index_event(cx, &super::IndexEvent::Committed(Vec::new()));
            assert!(!reading(cx), "ten commits a second read nothing");
        }
        trained.index_event(cx, &super::IndexEvent::IndexMoved);
        assert!(reading(cx));
        cx.run_until_parked();
        assert!(!reading(cx));
    }

    #[gpui_kit::test]
    fn grouping_says_when_the_index_is_missing_or_unreadable(cx: &mut TestAppContext) {
        let (dirs, handle, search) = beach_search(cx);
        let group = |cx: &mut TestAppContext| {
            search.update(cx, |s, cx| {
                s.set_grouping(ResultGrouping::None, cx);
                s.set_grouping(ResultGrouping::Topics, cx);
            });
            cx.run_until_parked();
            cx.update_window(handle, |_, w, cx| {
                w.render_frame(cx);
                let headers = w.try_find(("search-topic-header", 0usize)).is_some();
                (headers, w.find("search-status").label().unwrap().to_owned())
            })
            .unwrap()
        };
        assert_eq!(group(cx), (true, "5 matches".to_owned()));
        let [root, store] = dirs.each_ref().map(tempfile::TempDir::path);
        let root = explorer::canonical(root).unwrap();
        let profile = crate::search::resolve_profile(Some(store), None);
        let index = crate::search::index_path(store, profile, &root);
        std::fs::write(&index, "not a database").unwrap();
        assert_eq!(group(cx), (false, "Couldn't read search index".to_owned()));
        std::fs::remove_file(&index).unwrap();
        assert_eq!(
            group(cx),
            (false, "5 matches · No indexed files".to_owned())
        );
    }

    #[gpui_kit::test]
    fn pasting_many_files_adds_as_many_as_a_search_takes(cx: &mut TestAppContext) {
        let (dirs, handle, search) = beach_search(cx);
        let pasted: Vec<_> = (0..20)
            .map(|n| dirs[0].path().join(format!("pasted_{n}.txt")))
            .collect();
        for path in &pasted {
            std::fs::write(path, "x").unwrap();
        }
        let paths = ClipboardEntry::ExternalPaths(ExternalPaths(pasted.into()));
        cx.update(|cx| {
            cx.write_to_clipboard(ClipboardItem {
                entries: vec![paths],
            });
        });
        cx.update_window(handle, |_, w, cx| {
            search.update(cx, |s, cx| {
                assert!(s.paste_clipboard_seed(w, cx));
                assert_eq!(s.seeds.len(), super::MAX_SEEDS);
            });
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn failed_search_shows_error_not_no_matches_and_capped_status_shows_plus(
        cx: &mut TestAppContext,
    ) {
        let (_dirs, handle, search) = beach_search(cx);
        let template = cx.read_entity(&search, |s, _| s.visible[0].clone());
        search.update(cx, |s, cx| {
            s.visible.clear();
            s.results.hits.clear();
            s.error = Some("Model backend unavailable".into());
            cx.notify();
        });
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.try_find("search-empty").is_none());
            assert_eq!(
                w.find("search-error").label(),
                Some("Model backend unavailable")
            );
        })
        .unwrap();

        search.update(cx, |s, cx| {
            s.error = None;
            s.set_result_limit(crate::search::ResultLimit::Top50, cx);
            s.stop_job();
            let hits: Vec<super::Hit> = (0..50)
                .map(|i| super::Hit {
                    path: std::path::PathBuf::from(format!("/found/file_{i:03}.txt")),
                    ..template.clone()
                })
                .collect();
            let reply = super::Results {
                query: s.results.query.clone(),
                hits,
                capped: true,
                indexed: 120,
                complete: true,
                ..super::Results::default()
            };
            s.apply_outcome(Ok(reply), cx);
        });
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert_eq!(
                w.find("search-status").label(),
                Some("50+ matches · 120 indexed")
            );
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn reset_metadata_filters_preserves_mode_and_sensitivity(cx: &mut TestAppContext) {
        let (_dirs, _handle, search) = beach_search(cx);
        search.update(cx, |s, cx| {
            s.set_mode(crate::search::SearchMode::Exact, cx);
            s.set_sensitivity(crate::search::Sensitivity::Strict, cx);
            s.set_size_filter(crate::search::SizeFilter::Over50Mb, cx);
            s.set_result_limit(crate::search::ResultLimit::Top50, cx);
            s.reset_metadata_filters(cx);
            assert_eq!(s.options.mode, crate::search::SearchMode::Exact);
            assert_eq!(s.options.sensitivity, crate::search::Sensitivity::Strict);
            assert_eq!(s.options.size, crate::search::SizeFilter::Any);
            assert_eq!(s.options.limit, crate::search::ResultLimit::default());
        });
    }

    #[gpui_kit::test]
    fn headers_and_badges_say_whether_they_are_open(cx: &mut TestAppContext) {
        let (_dirs, handle, search) = beach_search(cx);
        let toggled = |cx: &mut TestAppContext, mode| {
            search.update(cx, |s, cx| s.set_grouping(mode, cx));
            cx.run_until_parked();
            cx.update_window(handle, |_, w, cx| w.render_frame(cx))
                .unwrap();
            let id: ElementId = cx.read_entity(&search, |s, _| {
                let slots = &s.groups.layout().unwrap().slots;
                match slots.iter().find_map(|slot| slot.role.badge()) {
                    Some((stack, ..)) => ("search-stack-badge", stack).into(),
                    None => ("search-topic-header", 0usize).into(),
                }
            });
            let mut expanded = || {
                cx.update_window(handle, |_, w, cx| {
                    w.render_frame(cx);
                    let expanded = w.find(id.clone()).expanded();
                    w.click(id.clone(), cx);
                    expanded
                })
                .unwrap()
            };
            [expanded(), expanded()]
        };
        let headers = toggled(cx, ResultGrouping::Topics);
        assert_eq!(headers, [Some(true), Some(false)]);
        let badges = toggled(cx, ResultGrouping::Stacks);
        assert_eq!(badges, [Some(false), Some(true)]);
    }
}

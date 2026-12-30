//! The gallery: which of the stage's two views shows, the tile with
//! keyboard focus, and the rules that move them.
//!
//! The stage shows either the gallery, a grid of the checked files, or the
//! file view, one file filling the pane. Any change to the checked files
//! shows the gallery when two or more are checked, the one file when one
//! is, and a blank stage when none is. A click or Enter on a file row, or
//! on a tile, opens that file in the file view; Esc there, or the grid
//! button, goes back to the gallery, focused on that file's tile. A
//! presentation leaves to the view it started from.
//!
//! The tile with keyboard focus is kept by node, as the tree's focus row
//! is, so it survives the gallery changing around it; while the gallery
//! shows it is always a checked file.

use std::collections::HashSet;
use std::hash::{BuildHasher as _, RandomState};

use explorer::HeldNode;
use gpui_kit::{Context, SharedString};

use super::history::{Record, SearchRecipe};
use super::{AppState, StateEvent};
use crate::menus::APP_NAME;

/// Which content the stage shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StageView {
    /// One file fills the pane: `current`, or nothing.
    #[default]
    File,
    /// The grid of the checked files.
    Gallery,
    /// The immediate contents of the current folder.
    Folder,
    /// A file opened from a folder, navigated among its visible siblings.
    FolderFile,
    /// Full-width hybrid search on the stage.
    Search,
}

/// How the immediate children of an opened folder are displayed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FolderLayout {
    /// Thumbnails and file names.
    #[default]
    Gallery,
    /// Rows with sortable columns.
    List,
    /// Disk usage charts, hidden-space breakdown, extensions, and largest files.
    Storage,
    /// GPU-native 2D Semantic Atlas and Concept Compass canvas.
    Atlas,
}

/// How gallery and folder tile thumbnails fit inside their 4:3 frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TileCrop {
    /// Whole thumbnail inset inside the 4:3 frame without cropping.
    #[default]
    Fit,
    /// Thumbnail fills the 4:3 frame edge-to-edge.
    Fill,
}

/// Default minimum width of a gallery tile, in pixels.
pub const TILE_SIZE_DEFAULT: f32 = 180.0;

/// Narrowest allowed minimum tile width, in pixels.
pub const TILE_SIZE_MIN: f32 = 120.0;

/// Widest allowed minimum tile width, in pixels.
pub const TILE_SIZE_MAX: f32 = 320.0;

/// Clamps a persisted or slider tile width into the valid range.
#[must_use]
pub(crate) fn clamp_tile_size(size: f32) -> f32 {
    if size.is_finite() {
        size.clamp(TILE_SIZE_MIN, TILE_SIZE_MAX)
    } else {
        TILE_SIZE_DEFAULT
    }
}

fn fresh_id(kind: &str) -> String {
    format!("{kind}-{:016x}", RandomState::new().hash_one(kind))
}

/// A keyboard movement over the tiles, in gallery order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TileMotion {
    /// One tile back, onto the row above from a row's first tile.
    Previous,
    /// One tile on, onto the row below from a row's last tile.
    Next,
    /// One row up.
    Up,
    /// One row down; to the last tile when the row below is too short.
    Down,
    /// This many rows up, stopping at the first tile.
    PageUp(usize),
    /// This many rows down, stopping at the last tile.
    PageDown(usize),
    First,
    Last,
}

/// Where `motion` takes tile focus from `from`, in a gallery of `len`
/// tiles laid out `columns` to a row.
pub(crate) fn tile_after(motion: TileMotion, from: usize, len: usize, columns: usize) -> usize {
    let last = len.saturating_sub(1);
    let columns = columns.max(1);
    match motion {
        TileMotion::Previous => from.saturating_sub(1),
        TileMotion::Next => (from + 1).min(last),
        TileMotion::Up => from.checked_sub(columns).unwrap_or(from),
        TileMotion::Down => match from + columns {
            below if below <= last => below,
            // A short last row: its last tile, if it is a row further down.
            _ if last / columns > from / columns => last,
            _ => from,
        },
        TileMotion::PageUp(rows) => from.saturating_sub(rows.max(1) * columns),
        TileMotion::PageDown(rows) => from.saturating_add(rows.max(1) * columns).min(last),
        TileMotion::First => 0,
        TileMotion::Last => last,
    }
}

impl AppState {
    /// The layout last chosen for browsing folders.
    #[must_use]
    pub fn folder_layout(&self) -> FolderLayout {
        self.folder_layout
    }

    pub(crate) fn set_folder_layout(&mut self, layout: FolderLayout, cx: &mut Context<Self>) {
        if self.folder_layout != layout {
            self.folder_layout = layout;
            cx.notify();
        }
    }

    /// Preferred minimum width of gallery and folder tiles, in pixels.
    #[must_use]
    pub fn tile_size(&self) -> f32 {
        self.tile_size
    }

    pub(crate) fn set_tile_size(&mut self, size: f32, cx: &mut Context<Self>) {
        let clamped = clamp_tile_size(size);
        if (self.tile_size - clamped).abs() >= 0.5 {
            self.tile_size = clamped;
            cx.notify();
        }
    }

    /// Preferred thumbnail aspect handling inside gallery and folder tiles.
    #[must_use]
    pub fn tile_crop(&self) -> TileCrop {
        self.tile_crop
    }

    pub(crate) fn toggle_tile_crop(&mut self, cx: &mut Context<Self>) {
        self.tile_crop = match self.tile_crop {
            TileCrop::Fit => TileCrop::Fill,
            TileCrop::Fill => TileCrop::Fit,
        };
        cx.notify();
    }

    /// Which view the stage is asked for. While presenting the stage shows
    /// the file whatever this says, and returns to it after.
    #[must_use]
    pub fn stage_view(&self) -> StageView {
        self.view
    }

    /// Whether the stage shows the gallery now: its view, and no
    /// presentation in front of it.
    #[must_use]
    pub fn shows_gallery(&self) -> bool {
        self.view == StageView::Gallery && !self.presenting
    }

    /// Whether the stage shows global hybrid search now.
    #[must_use]
    pub fn shows_search(&self) -> bool {
        self.view == StageView::Search && !self.presenting
    }

    /// Opens the full-width Stage Search view and records it in navigation
    /// history so Back returns directly to Search after opening a match.
    pub fn open_search(&mut self, cx: &mut Context<Self>) {
        if self.presenting {
            return;
        }
        self.clear_follow();
        self.clear_compare_silently();
        self.forget_pending_jump();
        self.view = StageView::Search;
        self.record(Record::Add);
        cx.emit(StateEvent::SearchOpened);
        cx.notify();
    }

    /// Opens Stage Search seeded with `path` for cross-modal "Find Similar"
    /// retrieval, recording a navigation history step so Back returns cleanly.
    pub fn find_similar(&mut self, path: std::path::PathBuf, cx: &mut Context<Self>) {
        self.find_similar_with_seeds(vec![crate::search::SeedTerm::positive_file(path)], cx);
    }

    /// Opens Stage Search seeded with an ordered list of positive/negative
    /// [`crate::search::SeedTerm`]s (used by Find Similar and Related rail steering).
    pub(crate) fn find_similar_with_seeds(
        &mut self,
        seeds: Vec<crate::search::SeedTerm>,
        cx: &mut Context<Self>,
    ) {
        self.open_similar_query(String::new(), seeds, explorer::KindFilter::All, cx);
    }

    pub(crate) fn open_similar_query(
        &mut self,
        query: String,
        seeds: Vec<crate::search::SeedTerm>,
        kind: explorer::KindFilter,
        cx: &mut Context<Self>,
    ) {
        if self.presenting {
            self.presenting = false;
        }
        self.clear_follow();
        self.clear_compare_silently();
        self.forget_pending_jump();
        if query.trim().is_empty() && kind == explorer::KindFilter::All {
            self.search_recipe = SearchRecipe {
                seeds: seeds.clone(),
                scope: self.search_recipe.scope.clone(),
                options: self.search_recipe.options,
                ..SearchRecipe::default()
            };
            self.pending_similar = Some(seeds);
            self.view = StageView::Search;
            self.record(Record::Add);
            cx.emit(StateEvent::FindSimilarRequested);
            cx.notify();
        } else {
            let saved_seeds = seeds
                .iter()
                .filter_map(|seed| {
                    seed.target
                        .file_path()
                        .map(|path| crate::persist::SavedSeed {
                            path: path.to_path_buf(),
                            polarity: seed.polarity,
                        })
                })
                .collect();
            let scope = match &self.search_recipe.scope {
                crate::search::SearchScope::AllFolders => None,
                crate::search::SearchScope::Folder(path) => Some(path.clone()),
            };
            let view = crate::persist::SavedSmartView {
                id: String::new(),
                name: String::new(),
                query,
                seeds: saved_seeds,
                kind,
                scope,
                mode: self.search_recipe.options.mode,
                sensitivity: self.search_recipe.options.sensitivity,
            };
            self.open_search_with_view(view, cx);
        }
    }

    pub(crate) fn open_search_with_view(
        &mut self,
        view: crate::persist::SavedSmartView,
        cx: &mut Context<Self>,
    ) {
        if self.presenting {
            self.presenting = false;
        }
        self.clear_follow();
        self.clear_compare_silently();
        self.forget_pending_jump();
        self.search_recipe = SearchRecipe {
            order: self.search_recipe.order,
            ..SearchRecipe::from(&view)
        };
        self.pending_smart_view = Some(view);
        self.view = StageView::Search;
        self.record(Record::Add);
        cx.emit(StateEvent::SmartViewRequested);
        cx.notify();
    }

    pub(crate) fn take_pending_similar(&mut self) -> Option<Vec<crate::search::SeedTerm>> {
        self.pending_similar.take()
    }

    /// Pinned semantic Smart Views shown in the sidebar (`STR-69`).
    #[must_use]
    pub fn smart_views(&self) -> &[crate::persist::SavedSmartView] {
        &self.smart_views
    }

    /// Pins a semantic Smart View in the sidebar, unless an identical search
    /// recipe is already pinned.
    pub fn pin_smart_view(
        &mut self,
        mut view: crate::persist::SavedSmartView,
        cx: &mut Context<Self>,
    ) {
        if !view.has_criteria() || self.smart_views.iter().any(|v| v.same_recipe(&view)) {
            return;
        }
        view.id = fresh_id("smart-view");
        self.smart_views.push(view);
        cx.notify();
    }

    /// Renames a pinned Smart View by `id` (ignores blank names).
    pub fn rename_smart_view(&mut self, id: &str, name: &str, cx: &mut Context<Self>) {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return;
        }
        if let Some(view) = self.smart_views.iter_mut().find(|v| v.id == id)
            && view.name != trimmed
        {
            trimmed.clone_into(&mut view.name);
            cx.notify();
        }
    }

    /// Removes a pinned Smart View by `id`.
    pub fn unpin_smart_view(&mut self, id: &str, cx: &mut Context<Self>) {
        let before = self.smart_views.len();
        self.smart_views.retain(|v| v.id != id);
        if self.smart_views.len() != before {
            cx.notify();
        }
    }

    /// Activates a pinned Smart View by `id`, switching to Stage Search and
    /// restoring its query text, `+`/`−` seeds, kind, scope, mode, and sensitivity.
    pub fn open_smart_view(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(view) = self.smart_views.iter().find(|v| v.id == id).cloned() else {
            return;
        };
        if self.presenting {
            self.presenting = false;
        }
        self.clear_follow();
        self.clear_compare_silently();
        self.forget_pending_jump();
        self.search_recipe = SearchRecipe {
            order: self.search_recipe.order,
            ..SearchRecipe::from(&view)
        };
        self.pending_smart_view = Some(view);
        self.view = StageView::Search;
        self.record(Record::Add);
        cx.emit(StateEvent::SmartViewRequested);
        cx.notify();
    }

    pub(crate) fn take_pending_smart_view(&mut self) -> Option<crate::persist::SavedSmartView> {
        self.pending_smart_view.take()
    }

    #[cfg(test)]
    pub(crate) const fn search_recipe(&self) -> &SearchRecipe {
        &self.search_recipe
    }

    /// Saved Personal Concepts trained by the user (`STR-106`).
    #[must_use]
    pub fn concepts(&self) -> &[crate::persist::SavedConcept] {
        &self.concepts
    }

    /// Saves a trained Personal Concept, or what one still saved has learned.
    pub fn save_concept(
        &mut self,
        mut concept: crate::persist::SavedConcept,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        if !concept.has_examples() {
            return None;
        }
        if !concept.id.trim().is_empty() {
            let existing = self.concepts.iter_mut().find(|c| c.id == concept.id)?;
            existing.positives = concept.positives;
            existing.negatives = concept.negatives;
            existing.weights = concept.weights;
            existing.bias = concept.bias;
            existing.example_vectors = concept.example_vectors;
            let id = existing.id.clone();
            cx.notify();
            return Some(id);
        }
        concept.id = fresh_id("concept");
        if concept.name.trim().is_empty() {
            concept.name = format!("Concept {}", self.concepts.len() + 1);
        }
        let id = concept.id.clone();
        self.concepts.push(concept);
        cx.notify();
        Some(id)
    }

    /// Renames a saved Personal Concept by `id`.
    pub fn rename_concept(&mut self, id: &str, name: &str, cx: &mut Context<Self>) {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return;
        }
        if let Some(concept) = self.concepts.iter_mut().find(|c| c.id == id)
            && concept.name != trimmed
        {
            trimmed.clone_into(&mut concept.name);
            cx.notify();
        }
    }

    /// Deletes a saved Personal Concept by `id`.
    pub fn delete_concept(&mut self, id: &str, cx: &mut Context<Self>) {
        let before = self.concepts.len();
        self.concepts.retain(|c| c.id != id);
        if self.concepts.len() != before {
            cx.notify();
        }
    }

    /// Opens a saved Personal Concept in Stage Search.
    pub fn open_concept(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(concept) = self.concepts.iter().find(|c| c.id == id).cloned() else {
            return;
        };
        if self.presenting {
            self.presenting = false;
        }
        self.clear_follow();
        self.clear_compare_silently();
        self.forget_pending_jump();
        self.search_recipe.text.clear();
        self.search_recipe.concept = Some(concept.id.clone());
        self.search_recipe.seeds = concept
            .positives
            .iter()
            .map(|p| crate::search::SeedTerm::positive_file(p.clone()))
            .chain(concept.negatives.iter().map(|p| {
                crate::search::SeedTerm::file(p.clone(), crate::search::SeedPolarity::Negative)
            }))
            .collect();
        self.pending_concept = Some(concept.id);
        self.view = StageView::Search;
        self.record(Record::Add);
        cx.emit(StateEvent::ConceptRequested);
        cx.notify();
    }

    pub(crate) fn take_pending_concept(&mut self) -> Option<String> {
        self.pending_concept.take()
    }

    /// Whether the Stage collapsible Related neighbor rail is toggled open.
    #[must_use]
    pub fn shows_related(&self) -> bool {
        self.related_open
    }

    #[must_use]
    pub fn can_toggle_related(&self) -> bool {
        !self.is_empty()
            && !self.shows_compare()
            && self.stage_title().is_some()
            && !matches!(
                self.stage_view(),
                StageView::Folder | StageView::Gallery | StageView::Search
            )
    }

    /// Toggles the collapsible Related neighbor rail beside the Stage file view.
    pub fn toggle_related(&mut self, cx: &mut Context<Self>) {
        if !self.related_open && !self.can_toggle_related() {
            return;
        }
        self.related_open = !self.related_open;
        cx.notify();
    }

    #[must_use]
    pub fn shows_inspector(&self) -> bool {
        self.inspector == super::InspectorPanel::Open
    }

    #[must_use]
    pub fn can_toggle_inspector(&self) -> bool {
        if self.is_empty() || self.is_presenting() {
            return false;
        }
        if self.shows_compare() {
            return true;
        }
        self.stage_title().is_some()
            && !matches!(
                self.stage_view(),
                StageView::Folder | StageView::Gallery | StageView::Search
            )
    }

    pub fn toggle_inspector(&mut self, cx: &mut Context<Self>) {
        let open = self.shows_inspector();
        if !open && !self.can_toggle_inspector() {
            return;
        }
        self.inspector = if open {
            super::InspectorPanel::Closed
        } else {
            super::InspectorPanel::Open
        };
        cx.notify();
    }

    pub fn close_inspector(&mut self, cx: &mut Context<Self>) {
        if self.shows_inspector() {
            self.inspector = super::InspectorPanel::Closed;
            cx.notify();
        }
    }

    pub(crate) fn take_pending_recipe(&mut self) -> Option<SearchRecipe> {
        self.pending_recipe.take()
    }

    pub(crate) fn keep_search_recipe(&mut self, recipe: SearchRecipe, cx: &mut Context<Self>) {
        let asked_for_another = self.pending_recipe.is_some()
            || self.pending_similar.is_some()
            || self.pending_smart_view.is_some()
            || self.pending_concept.is_some();
        if asked_for_another || self.search_recipe == recipe {
            return;
        }
        let other_seeds = self.search_recipe.seeds != recipe.seeds;
        self.search_recipe = recipe;
        if self.view == StageView::Search {
            self.record(Record::Replace);
        }
        if other_seeds {
            cx.notify();
        }
    }

    /// Leaves Stage Search via history if possible, otherwise returns to the
    /// file view.
    pub fn close_search(&mut self, cx: &mut Context<Self>) {
        if self.view != StageView::Search {
            return;
        }
        if self.can_go_back() {
            self.go_back(cx);
            if self.view != StageView::Search {
                return;
            }
        }
        self.view = StageView::File;
        self.settle_view();
        cx.notify();
    }

    /// Opens a hit chosen from Stage Search on the stage, pushing it onto
    /// navigation history after `Step::Search` and optionally carrying a
    /// matched text snippet or audio/video timestamp for jump-to-match.
    pub(crate) fn open_search_hit(
        &mut self,
        path: &std::path::Path,
        snippet: Option<crate::search::Snippet>,
        timestamp_ms: Option<u64>,
        query_vector: Option<std::sync::Arc<[f32]>>,
        present: bool,
        cx: &mut Context<Self>,
    ) {
        let pending_match = snippet.map(|snippet| super::PendingMatch {
            path: path.to_owned(),
            snippet,
        });
        let pending_seek = timestamp_ms.map(|timestamp_ms| super::PendingSeek {
            path: path.to_owned(),
            timestamp_ms,
        });
        let pending_heatmap = query_vector.map(|query_vector| super::PendingHeatmap {
            path: path.to_owned(),
            query_vector,
        });
        if let Some(node) = self.node_on_disk(path) {
            self.show(node, cx);
            self.pending_match = pending_match;
            self.pending_seek = pending_seek;
            self.pending_heatmap = pending_heatmap;
            if present {
                self.start_presenting(cx);
            } else if self.pending_match.is_some()
                || self.pending_seek.is_some()
                || self.pending_heatmap.is_some()
            {
                cx.notify();
            }
        } else {
            self.pending_match = pending_match;
            self.pending_seek = pending_seek;
            self.pending_heatmap = pending_heatmap;
            self.open_paths(vec![path.to_owned()], Vec::new(), cx);
        }
    }

    pub(super) fn forget_pending_jump(&mut self) {
        self.pending_link = None;
        self.pending_match = None;
        self.pending_seek = None;
        self.pending_heatmap = None;
    }

    pub(crate) fn pending_match(&self) -> Option<&super::PendingMatch> {
        self.pending_match.as_ref()
    }

    pub(crate) fn take_pending_match(&mut self) -> Option<super::PendingMatch> {
        self.pending_match.take()
    }

    pub(crate) fn pending_seek(&self) -> Option<&super::PendingSeek> {
        self.pending_seek.as_ref()
    }

    pub(crate) fn take_pending_seek(&mut self) -> Option<super::PendingSeek> {
        self.pending_seek.take()
    }

    pub(crate) fn pending_heatmap(&self) -> Option<&super::PendingHeatmap> {
        self.pending_heatmap.as_ref()
    }

    pub(crate) fn take_pending_heatmap(&mut self) -> Option<super::PendingHeatmap> {
        self.pending_heatmap.take()
    }

    /// Canonical paths of all open top-level root folders in the workspace.
    #[must_use]
    pub fn root_folders(&self) -> Vec<std::path::PathBuf> {
        let Some(explorer) = self.explorer.as_ref() else {
            return Vec::new();
        };
        let tree = explorer.tree();
        tree.folders()
            .filter(|&id| tree.kind(id).is_folder())
            .map(|id| tree.abs_path(id))
            .collect()
    }

    /// What the bar names the stage by: the file in the file view, "Gallery"
    /// while the gallery shows, "Search" while search shows, nothing while blank.
    #[must_use]
    pub fn stage_title(&self) -> Option<SharedString> {
        if self.shows_search() {
            return Some("Search".into());
        }
        if self.shows_compare() {
            return Some("Compare".into());
        }
        if self.shows_gallery() {
            return Some("Gallery".into());
        }
        Some(self.name(self.current?)?.to_owned().into())
    }

    /// The window's title: the stage's, or the application's name while the
    /// stage is blank.
    #[must_use]
    pub fn window_title(&self) -> SharedString {
        self.stage_title().unwrap_or_else(|| APP_NAME.into())
    }

    /// The tile with keyboard focus while the gallery shows.
    #[must_use]
    pub fn tile(&self) -> Option<HeldNode> {
        self.tile
    }

    /// Counts changes to what the gallery holds and in which order: the
    /// checks, the sort and the tree. The gallery redraws when it moves.
    pub(crate) fn gallery_version(&self) -> (u64, u64) {
        (self.tree_stamp(), self.gallery_changes)
    }

    /// A click on a drawn tile: opens its file in the file view. Does
    /// nothing and returns false when the tile is gone since it was drawn.
    pub(crate) fn open_tile(&mut self, tile: HeldNode, cx: &mut Context<Self>) -> bool {
        let still_drawn = self.explorer.as_ref().is_some_and(|explorer| {
            let id = explorer.tree().node(tile);
            id.is_some_and(|id| explorer.is_selected(id))
        });
        if still_drawn {
            self.open(tile, cx);
        }
        still_drawn
    }

    /// Enter in the gallery: opens the focused tile's file.
    pub fn open_focus_tile(&mut self, cx: &mut Context<Self>) {
        if self.shows_gallery()
            && let Some(tile) = self.tile
        {
            self.open(tile, cx);
        }
    }

    /// Opens the checked file `node` in the file view.
    fn open(&mut self, node: HeldNode, cx: &mut Context<Self>) {
        self.clear_follow();
        self.clear_compare_silently();
        self.fragment = None;
        self.forget_pending_jump();
        self.current = Some(node);
        self.set_tile(Some(node));
        self.view = StageView::File;
        self.record(Record::Add);
        cx.emit(StateEvent::CurrentMoved);
        cx.notify();
    }

    /// Esc in the file view, and its grid button: back to the gallery when
    /// two or more files are checked, its focus on the tile of the file
    /// that was showing (or the nearest checked file) and scrolled to it,
    /// a new step. Returns false, changing nothing, with fewer than two.
    pub fn show_gallery(&mut self, cx: &mut Context<Self>) -> bool {
        if self.view == StageView::FolderFile
            && !self.presenting
            && let Some(parent) = self.current.and_then(|current| {
                let tree = self.explorer.as_ref()?.tree();
                Some(tree.hold(tree.parent(tree.node(current)?)?))
            })
        {
            self.navigate(parent, cx);
            return true;
        }
        let shown = self.open_gallery(cx);
        if shown {
            self.record(Record::Add);
        }
        shown
    }

    /// Shows the gallery as [`AppState::show_gallery`] does, recording no
    /// step.
    fn open_gallery(&mut self, cx: &mut Context<Self>) -> bool {
        if self.gallery_len() < 2 || self.presenting {
            return false;
        }
        self.clear_follow();
        self.clear_compare_silently();
        self.forget_pending_jump();
        self.view = StageView::Gallery;
        self.set_tile(self.nearest_tile(self.current));
        cx.emit(StateEvent::RevealTile);
        cx.notify();
        true
    }

    /// Moves tile focus by `motion` in a grid `columns` tiles wide; returns
    /// the focused tile's place in the gallery.
    pub(crate) fn gallery_order_live(&self) -> Option<Vec<HeldNode>> {
        let order = self.gallery_order.as_ref()?;
        let explorer = self.explorer.as_ref()?;
        let tree = explorer.tree();
        let mut live: Vec<HeldNode> = order
            .iter()
            .copied()
            .filter(|&held| tree.node(held).is_some_and(|id| explorer.is_selected(id)))
            .collect();
        if live.is_empty() {
            return None;
        }
        if live.len() < explorer.gallery_len() {
            let ordered: HashSet<HeldNode> = live.iter().copied().collect();
            let checked_since = explorer.gallery().map(|id| tree.hold(id));
            live.extend(checked_since.filter(|held| !ordered.contains(held)));
        }
        Some(live)
    }

    pub(crate) fn move_tile(
        &mut self,
        motion: TileMotion,
        columns: usize,
        cx: &mut Context<Self>,
    ) -> Option<usize> {
        if !self.shows_gallery() {
            return None;
        }
        if let Some(order) = self.gallery_order_live() {
            let from = self
                .tile
                .and_then(|tile| order.iter().position(|&h| h == tile))
                .unwrap_or(0);
            let to = tile_after(motion, from, order.len(), columns);
            self.tile = order.get(to).copied();
            self.tile_at = to;
            cx.notify();
            return self.tile.map(|_| to);
        }
        let explorer = self.explorer.as_ref()?;
        let tree = explorer.tree();
        let len = explorer.gallery_len();
        let from = self
            .tile
            .and_then(|tile| explorer.gallery_position(tree.node(tile)?))
            .unwrap_or(0);
        let to = tile_after(motion, from, len, columns);
        self.tile = explorer.gallery_from(to).next().map(|id| tree.hold(id));
        self.tile_at = to;
        cx.notify();
        self.tile.map(|_| to)
    }

    /// Moves tile focus to the checked file `node`.
    pub(crate) fn focus_tile(&mut self, node: HeldNode, cx: &mut Context<Self>) {
        if self.shows_gallery() && self.is_on_screen(node) {
            self.set_tile(Some(node));
            cx.notify();
        }
    }

    /// How many files are checked: the gallery's size.
    pub(super) fn gallery_len(&self) -> usize {
        self.explorer
            .as_ref()
            .map_or(0, explorer::Explorer::gallery_len)
    }

    /// The checked file nearest `node`: itself when checked, else the next
    /// checked file after it, else the one before, else the first.
    pub(super) fn nearest_tile(&self, node: Option<HeldNode>) -> Option<HeldNode> {
        let explorer = self.explorer.as_ref()?;
        let tree = explorer.tree();
        node.and_then(|node| {
            let id = tree.node(node)?;
            if explorer.is_selected(id) {
                Some(id)
            } else {
                explorer
                    .gallery_next(id)
                    .or_else(|| explorer.gallery_previous(id))
            }
        })
        .or_else(|| explorer.gallery().next())
        .map(|id| tree.hold(id))
    }

    /// Puts tile focus on `tile` and remembers where it stands in the
    /// gallery.
    pub(super) fn set_tile(&mut self, tile: Option<HeldNode>) {
        self.tile = tile;
        if let Some(order) = self.gallery_order_live() {
            self.tile_at = tile
                .and_then(|t| order.iter().position(|&h| h == t))
                .unwrap_or_default();
            return;
        }
        let at = self
            .explorer
            .as_ref()
            .zip(tile)
            .and_then(|(explorer, tile)| {
                let id = explorer.tree().node(tile)?;
                explorer.gallery_position(id)
            });
        self.tile_at = at.unwrap_or_default();
    }

    /// After a change to the checks the person made, `current` having been
    /// `before`: the gallery with two or more checked files; the one file
    /// with one; a blank stage with none. The gallery's focus follows the
    /// file on the stage when the gallery was not showing or the change
    /// moved that file; otherwise it stays where it was.
    pub(super) fn show_for_checks(&mut self, before: Option<HeldNode>, cx: &mut Context<Self>) {
        if self.view == StageView::Search {
            return;
        }
        self.clear_compare_silently();
        match self.gallery_len() {
            0 => {
                self.current = None;
                self.view = StageView::File;
            }
            1 => {
                self.current = self
                    .explorer
                    .as_ref()
                    .and_then(|e| Some(e.tree().hold(e.gallery().next()?)));
                self.view = StageView::File;
            }
            _ => {
                let showing = self.view == StageView::Gallery;
                self.view = StageView::Gallery;
                if !showing || self.current != before {
                    self.set_tile(self.nearest_tile(self.current.or(self.tile)));
                    cx.emit(StateEvent::RevealTile);
                }
            }
        }
    }

    /// After any change to the gallery (the checks, a rescan, a folder
    /// removed, a view restored): a gallery left with fewer than two files
    /// gives way to the file view, and tile focus stays on a checked file.
    /// A focused file that went gives its focus to the file now at its
    /// place, as the tree's focus row does.
    pub(super) fn settle_view(&mut self) {
        self.gallery_changes += 1;
        let len = self.gallery_len();
        if (self.view == StageView::Search && self.is_empty())
            || (self.view == StageView::Gallery && len < 2)
            || (self.view == StageView::Folder
                && !self.current.is_some_and(|current| {
                    self.explorer.as_ref().is_some_and(|e| {
                        let tree = e.tree();
                        tree.node(current)
                            .is_some_and(|id| tree.kind(id).is_folder())
                    })
                }))
        {
            self.view = StageView::File;
        }
        let Some(explorer) = self.explorer.as_ref() else {
            self.tile = None;
            return;
        };
        if let Some(order) = self.gallery_order_live() {
            if let Some(at) = self
                .tile
                .and_then(|tile| order.iter().position(|&h| h == tile))
            {
                self.tile_at = at;
            } else {
                let at = self.tile_at.min(order.len().saturating_sub(1));
                self.tile = order.get(at).copied();
                self.tile_at = at;
            }
            return;
        }
        let tree = explorer.tree();
        if let Some(at) = self
            .tile
            .and_then(|tile| explorer.gallery_position(tree.node(tile)?))
        {
            self.tile_at = at;
        } else {
            let at = self.tile_at.min(len.saturating_sub(1));
            self.tile = explorer.gallery_from(at).next().map(|id| tree.hold(id));
            self.tile_at = at;
        }
    }

    /// Leaving a presentation that started from the gallery: its focus on
    /// the file presented last, scrolled to it.
    pub(super) fn back_from_presenting(&mut self, cx: &mut Context<Self>) {
        if self.view == StageView::Gallery {
            self.set_tile(self.nearest_tile(self.current));
            cx.emit(StateEvent::RevealTile);
        }
    }

    /// Restores the saved view once the folders are on screen: the gallery
    /// only while two or more files are checked. Records no step: the
    /// launch records what then shows, unless a file opened with it
    /// takes the stage first.
    pub(super) fn restore_view(&mut self, view: StageView, cx: &mut Context<Self>) {
        if view == StageView::Gallery {
            self.open_gallery(cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::{AppContext as _, Context, TestAppContext};

    use super::{TileMotion, tile_after};
    use crate::persist::{SavedConcept, SavedSmartView};
    use crate::state::{AppState, Launch};

    fn sunset() -> SavedSmartView {
        SavedSmartView {
            name: "sunset".into(),
            query: "sunset".into(),
            ..SavedSmartView::default()
        }
    }

    #[gpui_kit::test]
    fn pinning_a_renamed_smart_view_again_keeps_its_name(cx: &mut TestAppContext) {
        let state = cx.new(|cx| AppState::new(Launch::Empty, cx));
        state.update(cx, |state, cx| {
            state.pin_smart_view(sunset(), cx);
            let id = state.smart_views()[0].id.clone();
            state.rename_smart_view(&id, "Golden Hour", cx);
            state.pin_smart_view(sunset(), cx);
            let names: Vec<&str> = state.smart_views().iter().map(|v| &*v.name).collect();
            assert_eq!(names, ["Golden Hour"]);
        });
    }

    #[gpui_kit::test]
    fn no_two_copies_of_the_app_give_out_the_same_id(cx: &mut TestAppContext) {
        let mut ids = std::collections::HashSet::new();
        for _ in 0..2 {
            let state = cx.new(|cx| AppState::new(Launch::Empty, cx));
            state.update(cx, |state, cx| {
                state.pin_smart_view(sunset(), cx);
                assert!(ids.insert(state.smart_views()[0].id.clone()));
                let concept = SavedConcept {
                    positives: vec!["/art/a.png".into()],
                    example_vectors: std::collections::BTreeMap::from([(
                        "/art/a.png".into(),
                        vec![1.0, 0.0],
                    )]),
                    ..SavedConcept::default()
                };
                let id = state.save_concept(concept, cx).unwrap();
                assert_eq!(state.concepts()[0].id, id);
                let updated = SavedConcept {
                    id: id.clone(),
                    positives: vec!["/art/a.png".into(), "/art/b.png".into()],
                    example_vectors: std::collections::BTreeMap::from([
                        ("/art/a.png".into(), vec![1.0, 0.0]),
                        ("/art/b.png".into(), vec![0.0, 1.0]),
                    ]),
                    ..SavedConcept::default()
                };
                assert_eq!(
                    state.save_concept(updated, cx).as_deref(),
                    Some(id.as_str())
                );
                assert_eq!(state.concepts()[0].example_vectors.len(), 2);
                assert!(!state.can_toggle_related());
                state.toggle_related(cx);
                assert!(!state.shows_related());
                assert!(ids.insert(id));
            });
        }
    }

    #[test]
    fn left_and_right_run_through_the_rows_and_stop_at_the_ends() {
        // Seven tiles, three to a row: 0 1 2 / 3 4 5 / 6.
        let step = |motion, from| tile_after(motion, from, 7, 3);
        assert_eq!(step(TileMotion::Next, 2), 3, "a row's end leads on");
        assert_eq!(step(TileMotion::Previous, 3), 2, "a row's start leads back");
        assert_eq!(step(TileMotion::Next, 6), 6);
        assert_eq!(step(TileMotion::Previous, 0), 0);
    }

    #[test]
    fn up_and_down_keep_the_column_and_find_the_short_last_row() {
        let step = |motion, from| tile_after(motion, from, 7, 3);
        assert_eq!(step(TileMotion::Down, 1), 4);
        assert_eq!(step(TileMotion::Down, 3), 6);
        // Nothing under 4 or 5 in the short last row: its last tile.
        assert_eq!(step(TileMotion::Down, 4), 6);
        assert_eq!(step(TileMotion::Down, 5), 6);
        // The last row: nowhere further down.
        assert_eq!(step(TileMotion::Down, 6), 6);
        assert_eq!(step(TileMotion::Up, 6), 3);
        assert_eq!(step(TileMotion::Up, 2), 2);
        // Six tiles fill two rows: nothing below the last row.
        assert_eq!(tile_after(TileMotion::Down, 4, 6, 3), 4);
    }

    #[test]
    fn pages_move_by_whole_rows_and_stop_at_the_ends() {
        let step = |motion, from| tile_after(motion, from, 100, 4);
        assert_eq!(step(TileMotion::PageDown(3), 1), 13);
        assert_eq!(step(TileMotion::PageDown(3), 97), 99);
        assert_eq!(step(TileMotion::PageUp(3), 13), 1);
        assert_eq!(step(TileMotion::PageUp(3), 5), 0);
        assert_eq!(step(TileMotion::First, 50), 0);
        assert_eq!(step(TileMotion::Last, 50), 99);
        // No row fits: a page is still one row.
        assert_eq!(step(TileMotion::PageDown(0), 1), 5);
    }

    #[test]
    fn one_column_moves_by_one_either_way() {
        assert_eq!(tile_after(TileMotion::Down, 2, 5, 1), 3);
        assert_eq!(tile_after(TileMotion::Up, 2, 5, 0), 1);
    }

    #[gpui_kit::test]
    fn a_jump_that_never_landed_is_forgotten_when_the_person_goes_elsewhere(
        cx: &mut TestAppContext,
    ) {
        type Leave<'a> = &'a dyn Fn(&mut AppState, &mut Context<AppState>);

        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        for name in ["a.wav", "b.txt", "c.txt"] {
            std::fs::write(root.join(name), name).unwrap();
        }
        let state = cx.new(|cx| AppState::new(Launch::Folders(vec![root.clone()]), cx));
        cx.run_until_parked();
        let node = |state: &AppState, name: &str| state.node_on_disk(&root.join(name)).unwrap();
        let ways: [(&str, Leave<'_>); 6] = [
            ("a click", &|s, cx| s.show(node(s, "b.txt"), cx)),
            ("a listing", &|s, cx| s.navigate(node(s, "b.txt"), cx)),
            ("the keys", &|s, cx| s.show_next(cx)),
            ("back", &|s, cx| s.go_back(cx)),
            ("search", &|s, cx| s.open_search(cx)),
            ("compare", &|s, cx| {
                assert!(s.open_compare(vec![root.join("b.txt"), root.join("c.txt")], cx));
            }),
        ];
        for (way, leave) in ways {
            state.update(cx, |state, cx| {
                state.show(node(state, "c.txt"), cx);
                let query = Some(vec![1.0].into());
                state.open_search_hit(&root.join("a.wav"), None, Some(5_000), query, false, cx);
                assert!(state.pending_seek().is_some());
                leave(state, cx);
                assert!(state.pending_seek().is_none(), "{way}");
                assert!(state.pending_heatmap().is_none(), "{way}");
            });
        }
    }
}

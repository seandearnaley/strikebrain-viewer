//! Checks and the stage: toggling, Select all and Clear, the file on the
//! stage and moving through the gallery, and the presentation.

use std::sync::Arc;

use explorer::{Check, Explorer, HeldNode, KindFilter, NodeId};
use gpui_kit::Context;

use super::history::Record;
use super::{AppState, StateEvent};

impl AppState {
    /// Toggles a checkbox and applies the rules for `current`: checking a
    /// single file shows it; unchecking the file on the stage moves the stage
    /// to the next checked file, else the previous one, else nothing; an
    /// empty stage takes the first checked file.
    pub(crate) fn toggle_check(&mut self, node: HeldNode, cx: &mut Context<Self>) {
        let before = self.current;
        let Some(explorer) = self.explorer.as_mut() else {
            return;
        };
        let tree = Arc::clone(explorer.tree());
        let Some(id) = tree.node(node) else {
            return;
        };
        self.selection_anchor = Some(node);
        if !explorer.can_check(id) {
            return;
        }
        let current_was_checked = is_checked(explorer, self.current);
        explorer.toggle_check(id);

        if tree.is_file(id) && explorer.is_selected(id) {
            self.current = Some(node);
        } else {
            self.leave_unchecked_current(current_was_checked);
        }
        self.checks_changed(before, cx);
    }

    /// Checks every checkable row in the visible range between `anchor` and
    /// `node`. Collapsed folders check their visible descendants; expanded
    /// folders check only the descendants that fall inside the range unless
    /// the folder is the sole row in the range.
    pub(super) fn range_check(&mut self, anchor: HeldNode, node: HeldNode, cx: &mut Context<Self>) {
        let before = self.current;
        let Some(explorer) = self.explorer.as_mut() else {
            return;
        };
        let tree = Arc::clone(explorer.tree());
        let row_of = |held| explorer.row_of(tree.node(held)?);
        let Some(end) = row_of(node) else {
            return;
        };
        let start = row_of(anchor).unwrap_or(end);
        let (lo, hi) = if start <= end {
            (start, end)
        } else {
            (end, start)
        };
        let range: Vec<HeldNode> = explorer.rows()[lo..=hi]
            .iter()
            .map(|&id| tree.hold(id))
            .collect();
        let single = range.len() == 1;
        let mut changed = false;
        for id in range.into_iter().filter_map(|held| tree.node(held)) {
            if !explorer.can_check(id) {
                continue;
            }
            if tree.is_file(id) {
                if !explorer.is_selected(id) {
                    explorer.toggle_check(id);
                    changed = true;
                }
            } else if (single || !explorer.is_open(id)) && explorer.check(id) != Check::On {
                explorer.toggle_check(id);
                changed = true;
            }
        }
        if self.selection_anchor.is_none() {
            self.selection_anchor = Some(anchor);
        }
        if !changed {
            return;
        }
        if is_checked(explorer, Some(node)) {
            self.current = Some(node);
        }
        self.checks_changed(before, cx);
    }

    /// Toggles `node`'s check state from a gallery or folder tile checkbox.
    /// Inside Folder view, keeps the folder grid open so the user can check
    /// several items in place without leaving the folder.
    pub(crate) fn toggle_tile_check(&mut self, node: HeldNode, cx: &mut Context<Self>) {
        if self.view == super::StageView::Folder {
            self.toggle_check_in_place(node, cx);
            return;
        }
        self.toggle_check(node, cx);
    }

    pub(crate) fn staged_check(&self) -> Option<bool> {
        if !matches!(
            self.view,
            super::StageView::File | super::StageView::FolderFile
        ) {
            return None;
        }
        let (explorer, id) = self.current_node()?;
        (explorer.tree().is_file(id) && explorer.can_check(id)).then(|| explorer.is_selected(id))
    }

    pub(crate) fn toggle_staged_check(&mut self, cx: &mut Context<Self>) {
        let Some((current, selected)) = self.current.zip(self.staged_check()) else {
            return;
        };
        let ordered = |order: &Vec<HeldNode>| order.contains(&current);
        if !selected && !self.gallery_order.as_ref().is_some_and(ordered) {
            self.gallery_order = None;
        }
        self.toggle_check_in_place(current, cx);
    }

    fn toggle_check_in_place(&mut self, node: HeldNode, cx: &mut Context<Self>) {
        let Some(explorer) = self.explorer.as_mut() else {
            return;
        };
        let tree = Arc::clone(explorer.tree());
        let Some(id) = tree.node(node) else {
            return;
        };
        self.selection_anchor = Some(node);
        if !explorer.can_check(id) {
            return;
        }
        explorer.toggle_check(id);
        self.selection_changed();
        cx.notify();
    }

    /// Batch-checks all checkable files matching `paths` without leaving the
    /// current Folder/Storage view (used by Perceptual Near-Duplicates review).
    pub(crate) fn check_paths_in_folder(
        &mut self,
        paths: &[std::path::PathBuf],
        cx: &mut Context<Self>,
    ) {
        let Some(explorer) = self.explorer.as_mut() else {
            return;
        };
        let tree = Arc::clone(explorer.tree());
        let mut changed = false;
        for path in paths {
            let Some(id) = tree.find_abs(path) else {
                continue;
            };
            if tree.is_file(id) && explorer.can_check(id) && !explorer.is_selected(id) {
                explorer.toggle_check(id);
                changed = true;
            }
        }
        if changed {
            self.selection_changed();
            cx.notify();
        }
    }

    /// Replaces the checked selection with `paths` (from a Semantic Atlas lasso)
    /// and switches the Stage directly to Checked Gallery (or File view for one
    /// file), recording one navigation step so Back returns cleanly to the Atlas.
    pub(crate) fn open_lasso_gallery(
        &mut self,
        paths: &[std::path::PathBuf],
        cx: &mut Context<Self>,
    ) {
        let before = self.current;
        let Some(explorer) = self.explorer.as_mut() else {
            return;
        };
        let tree = Arc::clone(explorer.tree());
        let mut ids = Vec::new();
        for path in paths {
            if let Some(id) = tree.find_abs(path)
                && tree.is_file(id)
                && explorer.can_check(id)
            {
                ids.push(id);
            }
        }
        if ids.is_empty() {
            return;
        }
        explorer.clear_selection();
        for id in ids {
            if !explorer.is_selected(id) {
                explorer.toggle_check(id);
            }
        }
        self.presenting = false;
        self.checks_changed(before, cx);
    }

    /// Checks the storyboard's files and preserves their geodesic order in the gallery.
    pub(crate) fn open_storyboard_gallery(
        &mut self,
        paths: &[std::path::PathBuf],
        cx: &mut Context<Self>,
    ) {
        self.open_lasso_gallery(paths, cx);
        let ordered: Vec<HeldNode> = self.explorer.as_ref().map_or_default(|explorer| {
            let tree = explorer.tree();
            paths
                .iter()
                .filter_map(|path| tree.find_abs(path))
                .filter(|&id| tree.is_file(id) && explorer.is_selected(id))
                .map(|id| tree.hold(id))
                .collect()
        });
        if ordered.len() >= 2 {
            self.tile = ordered.first().copied();
            self.tile_at = 0;
            self.gallery_order = Some(ordered);
            self.gallery_changes += 1;
            cx.notify();
        }
    }

    /// Checks the file `node`, if it is not checked, and puts it on the
    /// stage as a check by hand does: a file opened with others. Records no
    /// step: the files opened together are one (see `settle_asked_files`).
    pub(super) fn check_and_show(&mut self, node: HeldNode, cx: &mut Context<Self>) {
        let before = self.current;
        let Some(explorer) = self.explorer.as_mut() else {
            return;
        };
        let tree = Arc::clone(explorer.tree());
        let Some(id) = tree.node(node) else {
            return;
        };
        if !explorer.is_selected(id) {
            explorer.toggle_check(id);
        }
        self.current = Some(node);
        self.settle_checks(before, cx);
    }

    /// Checks every file the filter shows: Select All.
    pub fn select_all(&mut self, cx: &mut Context<Self>) {
        let before = self.current;
        let Some(explorer) = self.explorer.as_mut() else {
            return;
        };
        explorer.select_all();
        self.checks_changed(before, cx);
    }

    /// Unchecks every file, hidden ones included: Clear.
    pub fn clear_selection(&mut self, cx: &mut Context<Self>) {
        let before = self.current;
        let Some(explorer) = self.explorer.as_mut() else {
            return;
        };
        let current_was_checked = is_checked(explorer, self.current);
        explorer.clear_selection();
        self.leave_unchecked_current(current_was_checked);
        self.checks_changed(before, cx);
    }

    /// After the person changed the checks, the file on the stage having
    /// been `before`: the stage shows what they hold, a new step.
    fn checks_changed(&mut self, before: Option<HeldNode>, cx: &mut Context<Self>) {
        self.clear_follow();
        self.gallery_order = None;
        self.fragment = None;
        self.forget_pending_jump();
        self.settle_checks(before, cx);
        self.record(Record::Add);
    }

    /// The stage shows what the checks hold, the file on the stage having
    /// been `before` (see `state/gallery.rs`). Records no step.
    fn settle_checks(&mut self, before: Option<HeldNode>, cx: &mut Context<Self>) {
        self.selection_changed();
        self.show_for_checks(before, cx);
        cx.notify();
    }

    /// Opens an entry on the stage without changing its checkbox.
    pub(crate) fn show(&mut self, node: HeldNode, cx: &mut Context<Self>) {
        self.clear_follow();
        if self.gallery_len() < 2 {
            self.show_browser_entry(node, Record::Add, cx);
            return;
        }
        self.fragment = None;
        self.forget_pending_jump();
        self.open_entry(node, cx);
        self.record(Record::Add);
    }

    pub(super) fn open_entry(&mut self, node: HeldNode, cx: &mut Context<Self>) {
        if !self.show_file(node, cx) {
            let is_folder = self.explorer.as_ref().is_some_and(|explorer| {
                let tree = explorer.tree();
                tree.node(node).is_some_and(|id| tree.kind(id).is_folder())
            });
            if !is_folder {
                return;
            }
            self.clear_compare_silently();
            self.current = Some(node);
            self.view = super::StageView::Folder;
            self.presenting = false;
            self.read_open_directory(node);
            cx.notify();
        }
    }

    /// Opens an entry from a folder listing or breadcrumb and reveals it in
    /// the sidebar.
    pub(crate) fn navigate(&mut self, node: HeldNode, cx: &mut Context<Self>) {
        if !self.is_on_screen(node) {
            return;
        }
        self.clear_follow();
        self.use_browsed_row(node);
        self.reveal(node, cx);
        self.show_browser_entry(node, Record::Add, cx);
    }

    pub(super) fn show_browser_entry(
        &mut self,
        node: HeldNode,
        record: Record,
        cx: &mut Context<Self>,
    ) {
        self.clear_follow();
        self.fragment = None;
        self.forget_pending_jump();
        self.open_entry(node, cx);
        if self.view == super::StageView::File
            && self.explorer.as_ref().is_some_and(|e| {
                let tree = e.tree();
                tree.node(node)
                    .filter(|&id| tree.is_file(id))
                    .and_then(|id| tree.parent(id))
                    .is_some_and(|p| !tree.is_joined() || p != NodeId::ROOT)
            })
        {
            self.view = super::StageView::FolderFile;
        }
        self.record(record);
    }

    /// Shows `node` in the file view as [`AppState::show`] does, recording
    /// no step. Returns whether `node` is a file.
    pub(super) fn show_file(&mut self, node: HeldNode, cx: &mut Context<Self>) -> bool {
        let is_file = self.explorer.as_ref().is_some_and(|explorer| {
            let tree = explorer.tree();
            tree.node(node).is_some_and(|id| tree.is_file(id))
        });
        if is_file {
            self.clear_compare_silently();
            self.fragment = None;
            self.pending_link = None;
            self.current = Some(node);
            self.view = super::StageView::File;
            cx.notify();
        }
        is_file
    }

    /// → on the stage: the next gallery file. From a file that is not
    /// checked, the first gallery file after it in display order. Stays
    /// put at the end of the gallery, and with nothing on the stage.
    pub fn show_next(&mut self, cx: &mut Context<Self>) {
        self.step(true, cx);
    }

    /// ← on the stage: the previous gallery file. From a file that is not
    /// checked, the last gallery file before it in display order.
    pub fn show_previous(&mut self, cx: &mut Context<Self>) {
        self.step(false, cx);
    }

    fn step(&mut self, forward: bool, cx: &mut Context<Self>) {
        if self.view == super::StageView::Folder {
            return;
        }
        self.move_to_neighbour(self.neighbour(forward), cx);
    }

    pub(crate) fn step_folder_of_kind(
        &mut self,
        kind: KindFilter,
        forward: bool,
        cx: &mut Context<Self>,
    ) {
        let to = self
            .explorer
            .as_ref()
            .zip(self.current)
            .and_then(|(e, current)| {
                let tree = e.tree();
                let to = e.sibling_file_of_kind(tree.node(current)?, forward, kind)?;
                Some(tree.hold(to))
            });
        self.move_to_neighbour(to, cx);
    }

    fn move_to_neighbour(&mut self, to: Option<HeldNode>, cx: &mut Context<Self>) {
        if let Some(to) = to {
            self.clear_follow();
            self.fragment = None;
            self.forget_pending_jump();
            self.current = Some(to);
            self.record(Record::Replace);
            cx.emit(StateEvent::CurrentMoved);
            cx.notify();
        }
    }

    pub(crate) fn neighbour(&self, forward: bool) -> Option<HeldNode> {
        let e = self.explorer.as_ref()?;
        let current_held = self.current?;
        if self.view != super::StageView::FolderFile
            && let Some(order) = self.gallery_order_live()
            && let Some(pos) = order.iter().position(|&h| h == current_held)
        {
            return if forward {
                order.get(pos + 1).copied()
            } else {
                pos.checked_sub(1).and_then(|ix| order.get(ix).copied())
            };
        }
        let current = e.tree().node(current_held)?;
        let to = if self.view == super::StageView::FolderFile {
            e.sibling_file(current, forward)
        } else if forward {
            e.gallery_next(current)
        } else {
            e.gallery_previous(current)
        };
        to.map(|id| e.tree().hold(id))
    }

    /// Whether the stage shows something to present: a file, or the checked
    /// files' gallery. A folder and a search show many, none of them open.
    #[must_use]
    pub fn can_present(&self) -> bool {
        use super::StageView;
        let shows_files = match self.view {
            StageView::File | StageView::FolderFile | StageView::Gallery => true,
            StageView::Folder | StageView::Search => false,
        };
        !self.presenting && !self.shows_compare() && shows_files && self.current.is_some()
    }

    /// Space or Enter on the stage: starts the presentation of the file on
    /// the stage, or from the gallery of its focused tile. Does nothing with
    /// no file there.
    pub fn start_presenting(&mut self, cx: &mut Context<Self>) {
        if !self.can_present() {
            return;
        }
        if self.shows_gallery() && self.tile.is_some() && self.tile != self.current {
            self.current = self.tile;
            // The tree keeps the presented file's row in view, as it does
            // when the stage's keys move the file.
            cx.emit(StateEvent::CurrentMoved);
        }
        self.presenting = true;
        cx.notify();
    }

    /// Esc in the presentation: back to the explorer and the view it
    /// started from, on the same file; the gallery focused on its tile.
    pub fn stop_presenting(&mut self, cx: &mut Context<Self>) {
        if self.presenting {
            self.presenting = false;
            self.back_from_presenting(cx);
            cx.notify();
        }
    }

    /// Space on the focus row.
    pub fn toggle_focus_check(&mut self, cx: &mut Context<Self>) {
        if let Some(focus) = self.focus {
            self.use_browsed_row(focus);
            self.toggle_check(focus, cx);
        }
    }

    /// Enter on the focus row.
    pub fn show_focus(&mut self, cx: &mut Context<Self>) {
        if let Some(focus) = self.focus {
            self.use_browsed_row(focus);
            self.open_row(focus, cx);
        }
    }

    /// After checks were removed: a `current` that was checked and no
    /// longer is moves to the next checked file, else the previous one,
    /// else nothing.
    fn leave_unchecked_current(&mut self, current_was_checked: bool) {
        let Some(explorer) = &self.explorer else {
            return;
        };
        let tree = explorer.tree();
        if let Some(current) = self.current.and_then(|current| tree.node(current))
            && current_was_checked
            && !explorer.is_selected(current)
        {
            self.current = explorer
                .gallery_next(current)
                .or_else(|| explorer.gallery_previous(current))
                .map(|id| tree.hold(id));
        }
    }

    /// After any change to the checks: recount, give an empty stage the
    /// first checked file, and keep the gallery's view and focus on what it
    /// holds now.
    pub(super) fn selection_changed(&mut self) {
        let Some(explorer) = &self.explorer else {
            self.selected = 0;
            self.settle_view();
            return;
        };
        self.selected = explorer.selection().count();
        if self.current.is_none() {
            let first = explorer.gallery().next();
            self.current = first.map(|id| explorer.tree().hold(id));
        }
        self.settle_view();
    }
}

fn is_checked(explorer: &Explorer, node: Option<HeldNode>) -> bool {
    node.and_then(|node| explorer.tree().node(node))
        .is_some_and(|id| explorer.is_selected(id))
}

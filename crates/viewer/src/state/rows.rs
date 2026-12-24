//! Moving over the rows: pointer presses on drawn rows, keyboard focus,
//! opening and closing folders, and the sort.

use std::sync::Arc;

use explorer::{Explorer, HeldNode, NodeId, SortKey};
use gpui_kit::Context;

use super::{AppState, DrawnRow, Motion, RowAction, StateEvent};

impl AppState {
    /// A press on a drawn row: focuses the row, then does `action` on it.
    /// Does nothing and returns false when the row is no longer on screen
    /// as it was drawn: the tree was replaced, or the rows changed under it.
    pub(crate) fn row_action(
        &mut self,
        row: DrawnRow,
        action: RowAction,
        cx: &mut Context<Self>,
    ) -> bool {
        let DrawnRow { ix, node } = row;
        let still_drawn = self.explorer.as_ref().is_some_and(|explorer| {
            let id = explorer.tree().node(node);
            id.is_some() && id == explorer.rows().get(ix).copied()
        });
        if !still_drawn {
            return false;
        }
        let previous_focus = self.focus;
        self.use_browsed_row(node);
        self.set_focus(node, ix);
        match action {
            RowAction::Show => {
                self.selection_anchor = Some(node);
                self.show(node, cx);
            }
            RowAction::Open => {
                self.selection_anchor = Some(node);
                self.open_row(node, cx);
            }
            RowAction::ToggleCheck => self.toggle_check(node, cx),
            RowAction::RangeCheck => {
                let anchor = self.selection_anchor.or(previous_focus).unwrap_or(node);
                self.range_check(anchor, node, cx);
            }
            RowAction::ToggleOpen => self.toggle_folder(node, cx),
            RowAction::Remove => self.remove_held_folder(node, cx),
        }
        cx.notify();
        true
    }

    /// Enters a file or a folder explicitly opened from the sidebar.
    pub(super) fn open_row(&mut self, node: HeldNode, cx: &mut Context<Self>) {
        let opens = |e: &Explorer, id| e.can_open(id) && !e.is_open(id);
        if self
            .explorer
            .as_ref()
            .is_some_and(|e| e.tree().node(node).is_some_and(|id| opens(e, id)))
        {
            self.toggle_folder(node, cx);
        }
        self.show_browser_entry(node, super::history::Record::Add, cx);
    }

    /// Moves keyboard focus; returns the new focus row.
    pub(crate) fn move_focus(&mut self, motion: Motion, cx: &mut Context<Self>) -> Option<usize> {
        let explorer = self.explorer.as_ref()?;
        let last = explorer.rows().len().checked_sub(1)?;
        let from = self.focus_index().unwrap_or(0);
        let to = match motion {
            Motion::Up(n) => from.saturating_sub(n),
            Motion::Down(n) => from.saturating_add(n).min(last),
            Motion::First => 0,
            Motion::Last => last,
        };
        let node = explorer.tree().hold(explorer.rows()[to]);
        self.use_browsed_row(node);
        self.set_focus(node, to);
        self.show_browser_entry(node, super::history::Record::Replace, cx);
        cx.notify();
        Some(to)
    }

    /// → on the focus row: opens a closed folder, or focuses the first
    /// child of an open one. Returns the new focus row.
    pub fn expand(&mut self, cx: &mut Context<Self>) -> Option<usize> {
        let row = self.focus_index()?;
        let node = self.focus?;
        self.use_browsed_row(node);
        let explorer = self.explorer.as_mut()?;
        let tree = Arc::clone(explorer.tree());
        let id = tree.node(node)?;
        if !explorer.can_open(id) {
            return Some(row);
        }
        if !explorer.is_open(id) {
            explorer.set_open(id, true);
            self.read_open_directory(node);
            cx.notify();
            return Some(row);
        }
        let child = explorer.rows().get(row + 1).copied();
        match child {
            Some(child) if tree.parent(child) == Some(id) => {
                let child = tree.hold(child);
                self.set_focus(child, row + 1);
                self.show_browser_entry(child, super::history::Record::Replace, cx);
                cx.notify();
                Some(row + 1)
            }
            _ => {
                self.read_open_directory(node);
                Some(row)
            }
        }
    }

    /// ← on the focus row: closes an open folder, or focuses the parent
    /// folder. Returns the new focus row.
    pub fn collapse(&mut self, cx: &mut Context<Self>) -> Option<usize> {
        let row = self.focus_index()?;
        let node = self.focus?;
        self.use_browsed_row(node);
        let explorer = self.explorer.as_mut()?;
        let tree = Arc::clone(explorer.tree());
        let id = tree.node(node)?;
        if explorer.can_open(id) && explorer.is_open(id) {
            explorer.set_open(id, false);
            cx.notify();
            return Some(row);
        }
        let parent = tree.parent(id).filter(|&p| p != NodeId::ROOT);
        let Some((parent, parent_row)) =
            parent.and_then(|parent| Some((tree.hold(parent), explorer.row_of(parent)?)))
        else {
            return Some(row);
        };
        self.set_focus(parent, parent_row);
        self.show_browser_entry(parent, super::history::Record::Replace, cx);
        cx.notify();
        Some(parent_row)
    }

    /// Opens or closes a folder: its chevron. Focus is already on it, and
    /// the rows above it do not move.
    fn toggle_folder(&mut self, node: HeldNode, cx: &mut Context<Self>) {
        if let Some(explorer) = self.explorer.as_mut() {
            let tree = Arc::clone(explorer.tree());
            let Some(id) = tree.node(node) else {
                return;
            };
            explorer.toggle_folder(id);
            self.read_open_directory(node);
            cx.notify();
        }
    }

    /// Opens every folder: Expand All.
    pub fn expand_all(&mut self, cx: &mut Context<Self>) {
        if let Some(explorer) = self.explorer.as_mut() {
            explorer.expand_all();
            self.rows_replaced(cx);
        }
    }

    /// Closes every folder: Collapse All. Focus inside a
    /// folder moves to its top-level folder.
    pub fn collapse_all(&mut self, cx: &mut Context<Self>) {
        if let Some(explorer) = self.explorer.as_mut() {
            explorer.collapse_all();
            self.rows_replaced(cx);
        }
    }

    /// Opens `node` and every readable folder under it.
    pub(crate) fn expand_subtree(&mut self, node: HeldNode, cx: &mut Context<Self>) {
        if let Some(explorer) = self.explorer.as_mut() {
            let tree = Arc::clone(explorer.tree());
            let Some(id) = tree.node(node) else {
                return;
            };
            explorer.expand_subtree(id);
            self.read_open_directory(node);
            self.rows_replaced(cx);
        }
    }

    /// Closes `node` and every folder under it.
    pub(crate) fn collapse_subtree(&mut self, node: HeldNode, cx: &mut Context<Self>) {
        if let Some(explorer) = self.explorer.as_mut() {
            let tree = Arc::clone(explorer.tree());
            let Some(id) = tree.node(node) else {
                return;
            };
            explorer.collapse_subtree(id);
            self.rows_replaced(cx);
        }
    }

    pub(crate) fn remove_held_folder(&mut self, node: HeldNode, cx: &mut Context<Self>) {
        if let Some(id) = self.on_screen(node) {
            self.remove_folder(id, cx);
        }
    }

    /// The active sort order.
    #[must_use]
    pub fn sort(&self) -> explorer::Sort {
        self.sort
    }

    /// A click on a column header: sorts by `key`, or flips the direction
    /// when the tree is already sorted by it.
    pub fn sort_by(&mut self, key: SortKey, cx: &mut Context<Self>) {
        if let Some(explorer) = self.explorer.as_ref() {
            self.set_sort(explorer.sort().clicked(key), cx);
        }
    }

    pub(crate) fn set_sort(&mut self, sort: explorer::Sort, cx: &mut Context<Self>) {
        if let Some(explorer) = &mut self.explorer
            && explorer.sort() != sort
        {
            explorer.set_sort(sort);
            self.sort = sort;
            // The gallery's order is the display order.
            self.gallery_changes += 1;
            self.rows_replaced(cx);
        }
    }

    /// After a command rebuilt the rows: keep focus on a row and tell the
    /// views.
    pub(super) fn rows_replaced(&mut self, cx: &mut Context<Self>) {
        self.settle_focus();
        cx.emit(StateEvent::RowsReplaced);
        cx.notify();
    }

    /// Keeps `focus` on a row on screen after the rows changed. A focus row
    /// that is gone moves to its deepest folder still on screen, else to
    /// the first row. One pass over the rows, stopping at the focus row.
    pub(super) fn settle_focus(&mut self) {
        let Some(explorer) = &self.explorer else {
            return;
        };
        let (rows, tree) = (explorer.rows(), explorer.tree());
        let first = rows.first().map(|&id| tree.hold(id));
        let Some(focus) = self.focus.and_then(|focus| tree.node(focus)) else {
            self.focus = first;
            self.focus_row = 0;
            return;
        };
        if rows.get(self.focus_row) == Some(&focus) {
            return;
        }
        let mut nearest = None;
        for (row, &id) in rows.iter().enumerate() {
            if id == focus {
                self.focus_row = row;
                return;
            }
            if tree.subtree(id).contains(&focus.index()) {
                nearest = Some((row, tree.hold(id)));
            }
        }
        if let Some((row, node)) = nearest {
            self.set_focus(node, row);
        } else {
            self.focus = first;
            self.focus_row = 0;
        }
    }
}

//! [`Explorer`]: the one object the app talks to.
//!
//! It owns the shared tree and everything a view adds to it: the checked
//! files, the open folders, the filter's result, the sort and the rows on
//! screen. It is a plain struct, with no async and no UI types; the app
//! calls it on the UI thread and runs the slow parts (a scan, sizes, a
//! filter on a large tree) on background threads with the types this crate
//! gives it for that.

use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use fixedbitset::FixedBitSet;

use crate::bits::Ranks;
use crate::remap::IdMap;
use crate::rows::flatten;
use crate::sort::DisplayOrder;
use crate::{
    Check, HeldNode, Kind, KindFilter, NodeId, Query, Selection, Sort, Tree, Visibility, filter,
};

mod filtering;
mod folders;
mod gallery;
mod row;
mod saved;
#[cfg(test)]
mod tests;

pub use filtering::{FilterJob, FilterResult};
pub use gallery::Gallery;
pub use row::RowView;
pub use saved::{SavedFolder, SavedSelection, ViewSnapshot};

/// A view of one tree: checks, open folders, filter, sort and rows.
///
/// Every method taking a [`NodeId`] expects an id of the current tree and
/// panics on one past its end.
pub struct Explorer {
    tree: Arc<Tree>,
    selection: Selection,
    /// Folders the user opened. A filter leaves it alone; it returns when
    /// the filter clears.
    expanded: FixedBitSet,
    /// Folders closed by hand while a filter is active. Reset whenever the
    /// query text or the kind changes.
    collapsed: FixedBitSet,
    visibility: Visibility,
    /// The filter most recently asked for, and the one `visibility` shows.
    requested: (String, KindFilter),
    applied: (String, KindFilter),
    /// The newest filter generation. Jobs hold a handle and stop once it
    /// moves past theirs.
    generation: Arc<AtomicU64>,
    sort: Sort,
    order: DisplayOrder,
    rows: Vec<NodeId<'static>>,
    hidden: Option<(FixedBitSet, Ranks)>,
    hidden_stamp: u64,
    /// The checked files in display order under a sort other than the
    /// tree's own; made on first use, dropped on any change to the checks,
    /// the order or the tree.
    gallery: OnceLock<Box<[NodeId<'static>]>>,
}

impl fmt::Debug for Explorer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Explorer")
            .field("tree", &self.tree)
            .field("rows", &self.rows.len())
            .field("selected", &self.selection.count())
            .field("filter", &self.applied)
            .field("sort", &self.sort)
            .finish_non_exhaustive()
    }
}

impl Explorer {
    /// A view of `tree` with nothing checked, every folder closed, no
    /// filter, and Name ascending. The rows are the root's children.
    #[must_use]
    pub fn new(tree: Arc<Tree>) -> Self {
        let n = tree.node_count();
        let mut explorer = Self {
            selection: Selection::new(&tree),
            expanded: FixedBitSet::with_capacity(n),
            collapsed: FixedBitSet::with_capacity(n),
            visibility: Visibility::all(),
            requested: (String::new(), KindFilter::All),
            applied: (String::new(), KindFilter::All),
            generation: Arc::new(AtomicU64::new(0)),
            sort: Sort::default(),
            order: DisplayOrder::default(),
            rows: Vec::new(),
            hidden: None,
            hidden_stamp: 0,
            gallery: OnceLock::new(),
            tree,
        };
        explorer.rebuild_rows();
        explorer
    }

    /// The tree on view. Clone the `Arc` to hand it to a background thread,
    /// for example for [`crate::read_sizes`].
    #[must_use]
    pub fn tree(&self) -> &Arc<Tree> {
        &self.tree
    }

    /// Immediate children in the current display order, including folded rows.
    #[must_use]
    pub fn children(&self, folder: NodeId) -> &[NodeId<'_>] {
        self.order.children(&self.tree, folder)
    }

    /// The adjacent visible file in the same folder, in display order.
    #[must_use]
    pub fn sibling_file(&self, id: NodeId, forward: bool) -> Option<NodeId<'_>> {
        self.sibling_file_of_kind(id, forward, KindFilter::All)
    }

    /// The adjacent visible sibling file matching `kind` in display order.
    #[must_use]
    pub fn sibling_file_of_kind(
        &self,
        id: NodeId,
        forward: bool,
        kind: KindFilter,
    ) -> Option<NodeId<'_>> {
        let siblings = self.children(self.tree.parent(id)?);
        let ix = siblings
            .binary_search_by_key(&self.order.position(id), |&child| {
                self.order.position(child)
            })
            .ok()?;
        let visible_file = |&child: &NodeId| {
            self.tree.is_file(child)
                && !self.is_hidden(child)
                && self.visibility.is_visible(child)
                && kind.passes(self.tree.extension(child))
        };
        if forward {
            siblings[ix + 1..].iter().copied().find(visible_file)
        } else {
            siblings[..ix].iter().rev().copied().find(visible_file)
        }
    }

    /// The nodes on screen, top to bottom. The root is never a row.
    #[must_use]
    pub fn rows(&self) -> &[NodeId<'_>] {
        &self.rows
    }

    /// The row showing `id`, if it is on screen. A linear search over the
    /// rows: fine for a click or a key press, not for every row each frame.
    #[must_use]
    pub fn row_of(&self, id: NodeId) -> Option<usize> {
        self.rows.iter().position(|&row| row == id)
    }

    /// Whether the folder shows its children: under an active filter, when
    /// something below it is visible and it was not closed by hand;
    /// otherwise when the user opened it. Files and unreadable folders are
    /// never open; the root, whose children are the top rows, always is.
    #[must_use]
    pub fn is_open(&self, id: NodeId) -> bool {
        if id == NodeId::ROOT {
            true
        } else if self.visibility.is_active() {
            self.visibility.opens(id) && !self.collapsed.contains(id.index())
        } else {
            self.tree.kind(id) == Kind::Dir && self.expanded.contains(id.index())
        }
    }

    /// Whether the folder has a chevron: a readable folder, or under an
    /// active filter a folder with something visible below it. False for
    /// the root, files, unreadable folders, and a folder the filter shows
    /// only for its name. An empty folder can open, showing nothing.
    #[must_use]
    pub fn can_open(&self, id: NodeId) -> bool {
        if id == NodeId::ROOT {
            false
        } else if self.visibility.is_active() {
            self.visibility.opens(id)
        } else {
            self.tree.kind(id) == Kind::Dir
        }
    }

    /// The chevron: opens or closes a folder. See [`Explorer::set_open`].
    pub fn toggle_folder(&mut self, id: NodeId) {
        self.set_open(id, !self.is_open(id));
    }

    /// Opens or closes a folder that [`Explorer::can_open`]; anything else
    /// is ignored. Under an active filter this changes only the filter's
    /// temporary state, which lasts until the query or kind changes; the
    /// stored open folders return when the filter clears.
    pub fn set_open(&mut self, id: NodeId, open: bool) {
        self.catch_up();
        if !self.can_open(id) || self.is_open(id) == open {
            return;
        }
        if self.visibility.is_active() {
            self.collapsed.set(id.index(), !open);
        } else {
            self.expanded.set(id.index(), open);
        }
        self.rebuild_rows();
    }

    /// Opens every folder. Under an active filter, reopens the folders
    /// closed by hand and leaves the stored open folders as they are.
    pub fn expand_all(&mut self) {
        self.catch_up();
        if self.visibility.is_active() {
            self.collapsed.clear();
        } else {
            self.expanded = self.all_folders();
        }
        self.rebuild_rows();
    }

    /// Closes every folder. Under an active filter, closes them only until
    /// the query or kind changes, and leaves the stored open folders as they
    /// are.
    pub fn collapse_all(&mut self) {
        self.catch_up();
        if self.visibility.is_active() {
            self.collapsed = self.all_folders();
        } else {
            self.expanded.clear();
        }
        self.rebuild_rows();
    }

    /// Opens `id` and every readable folder inside its subtree. Under an
    /// active filter, reopens matching folders in the subtree closed by hand
    /// and leaves the stored open folders as they are.
    pub fn expand_subtree(&mut self, id: NodeId) {
        self.set_subtree_open(id, true);
    }

    /// Closes `id` and every folder inside its subtree. Under an active
    /// filter, closes them only until the query or kind changes, and leaves
    /// the stored open folders as they are.
    pub fn collapse_subtree(&mut self, id: NodeId) {
        self.set_subtree_open(id, false);
    }

    fn set_subtree_open(&mut self, id: NodeId, open: bool) {
        self.catch_up();
        if id == NodeId::ROOT || self.tree.kind(id) != Kind::Dir {
            return;
        }
        let active = self.visibility.is_active();
        let mut changed = false;
        for index in self.tree.subtree(id) {
            let node = NodeId::from_index(index);
            if !self.can_open(node) {
                continue;
            }
            if active {
                let was = self.collapsed.contains(index);
                if was == open {
                    self.collapsed.set(index, !open);
                    changed = true;
                }
            } else {
                let was = self.expanded.contains(index);
                if was != open {
                    self.expanded.set(index, open);
                    changed = true;
                }
            }
        }
        if changed {
            self.rebuild_rows();
        }
    }

    /// Opens every folder above `id` so it is on screen, and returns its
    /// row. `None` for the root, or for a node the active filter hides.
    pub fn reveal(&mut self, id: NodeId) -> Option<usize> {
        self.catch_up();
        if id == NodeId::ROOT || !self.visibility.is_visible(id) || self.is_hidden(id) {
            return None;
        }
        let active = self.visibility.is_active();
        let mut changed = false;
        let mut node = id;
        while let Some(parent) = self.tree.parent(node).filter(|&p| p != NodeId::ROOT) {
            let bit = parent.index();
            if active {
                changed |= self.collapsed.contains(bit);
                self.collapsed.remove(bit);
            } else {
                changed |= !self.expanded.contains(bit);
                self.expanded.insert(bit);
            }
            node = parent;
        }
        if changed {
            self.rebuild_rows();
        }
        self.row_of(id)
    }

    /// The checkbox of `id`. A folder counts only the files the active
    /// filter shows.
    #[must_use]
    pub fn check(&self, id: NodeId) -> Check {
        let excluded = self.hidden.as_ref().map(|(bits, ranks)| (bits, ranks));
        self.selection
            .check_excluding(&self.tree, &self.visibility, id, excluded)
    }

    /// Whether the file `id` is checked.
    #[must_use]
    pub fn is_selected(&self, id: NodeId) -> bool {
        self.selection.is_selected(id)
    }

    /// The checked files.
    #[must_use]
    pub fn selection(&self) -> &Selection {
        &self.selection
    }

    /// Whether a checkbox can address the whole row. Individual files
    /// are always available; a partial directory still has unknown members.
    #[must_use]
    pub fn can_check(&self, id: NodeId) -> bool {
        self.tree.is_file(id) || !self.tree.is_partial(id)
    }

    /// A click on a checkbox: flips a file; clears a checked folder, hidden
    /// files included; otherwise checks every file of the folder that the
    /// filter shows.
    pub fn toggle_check(&mut self, id: NodeId) {
        if !self.can_check(id) {
            return;
        }
        self.catch_up();
        let excluded = self.hidden.as_ref().map(|(bits, ranks)| (bits, ranks));
        self.selection
            .toggle_excluding(&self.tree, &self.visibility, id, excluded);
        self.forget_gallery();
    }

    /// Checks every file the filter shows. Checked files stay checked.
    pub fn select_all(&mut self) {
        self.catch_up();
        let excluded = self.hidden.as_ref().map(|(bits, _)| bits);
        self.selection
            .select_all_excluding(&self.tree, &self.visibility, excluded);
        self.forget_gallery();
    }

    /// Unchecks everything.
    pub fn clear_selection(&mut self) {
        self.catch_up();
        self.selection.clear();
        self.forget_gallery();
    }

    /// The current sort.
    #[must_use]
    pub fn sort(&self) -> Sort {
        self.sort
    }

    /// Re-sorts every folder's children and rebuilds the rows.
    pub fn set_sort(&mut self, sort: Sort) {
        self.catch_up();
        if sort != self.sort {
            self.sort = sort;
            self.order = DisplayOrder::new(&self.tree, sort);
            self.forget_gallery();
            self.rebuild_rows();
        }
    }

    /// Call after [`crate::read_sizes`] filled this tree's sizes: a Size
    /// sort made before they arrived is redone with them. Every other
    /// method that changes the view checks for that too, so a forgotten
    /// call leaves the order stale only until the next change.
    pub fn sizes_loaded(&mut self) {
        self.catch_up();
    }

    /// The filter's result on the current tree.
    #[must_use]
    pub fn visibility(&self) -> &Visibility {
        &self.visibility
    }

    /// How many files the filter applied shows, in closed folders too: every
    /// file with none, excluding any optimistically hidden nodes.
    #[must_use]
    pub fn visible_file_count(&self) -> usize {
        let range = 0..self.tree.node_count();
        let base = self.visibility.file_count(&self.tree, range.clone());
        let Some((hidden, ranks)) = &self.hidden else {
            return base;
        };
        let universe = self.visibility.universe_files(&self.tree).as_slice();
        let hidden = hidden.as_slice();
        let hidden_visible_files = ranks.count(|w| hidden[w] & universe[w], range);
        base.saturating_sub(hidden_visible_files)
    }

    /// Whether `id` is optimistically hidden.
    #[must_use]
    pub fn is_hidden(&self, id: NodeId) -> bool {
        self.hidden
            .as_ref()
            .is_some_and(|(bits, _)| bits.contains(id.index()))
    }

    /// Whether any node is optimistically hidden.
    #[must_use]
    pub const fn has_hidden(&self) -> bool {
        self.hidden.is_some()
    }

    /// Stamp bumped when the hidden-node set changes.
    #[must_use]
    pub const fn hidden_stamp(&self) -> u64 {
        self.hidden_stamp
    }

    /// Immediate children of `folder` that are not hidden.
    #[must_use]
    pub fn visible_child_count(&self, folder: NodeId) -> usize {
        let children = self.children(folder);
        let Some((hidden, _)) = &self.hidden else {
            return children.len();
        };
        children
            .iter()
            .filter(|&&child| !hidden.contains(child.index()))
            .count()
    }

    /// Hides every node and subtree matching `paths`; returns whether the mask changed.
    pub fn set_hidden_paths(&mut self, paths: &[PathBuf]) -> bool {
        self.catch_up();
        let next = if paths.is_empty() {
            None
        } else {
            let mut bits = FixedBitSet::with_capacity(self.tree.node_count());
            let mut any = false;
            for path in paths {
                if let Some(id) = self.tree.find_abs(path)
                    && id != NodeId::ROOT
                {
                    bits.insert_range(self.tree.subtree(id));
                    any = true;
                }
            }
            any.then_some(bits)
        };
        if next.as_ref() == self.hidden.as_ref().map(|(bits, _)| bits) {
            return false;
        }
        if let Some(bits) = &next {
            self.selection.difference_with(bits);
            self.forget_gallery();
        }
        self.hidden = next.map(|bits| {
            let ranks = hidden_ranks(&self.tree, &self.visibility, &bits);
            (bits, ranks)
        });
        self.hidden_stamp = self.hidden_stamp.wrapping_add(1);
        self.rebuild_rows();
        true
    }

    /// Whether the rows on screen are filtered: a query or a kind other
    /// than [`KindFilter::All`] has been applied.
    #[must_use]
    pub fn is_filter_active(&self) -> bool {
        self.visibility.is_active()
    }

    /// Where `current` goes across `map`, from the tree still on view: see
    /// [`Explorer::add_folder`].
    fn carry_current(&self, map: &IdMap, current: HeldNode) -> Option<NodeId<'static>> {
        let current = self.tree.node(current)?;
        let survives = |file: &NodeId| map.new_id(*file).is_some();
        map.new_id(current).or_else(|| {
            let after =
                std::iter::successors(self.gallery_next(current), |&file| self.gallery_next(file))
                    .find(survives);
            let nearest = after.or_else(|| {
                std::iter::successors(self.gallery_previous(current), |&file| {
                    self.gallery_previous(file)
                })
                .find(survives)
            });
            nearest.and_then(|old| map.new_id(old))
        })
    }

    /// Moves every piece of state to `tree` through `map`, reruns the filter
    /// asked for on it, and supersedes every running filter job. A folder whose every file was checked has
    /// every file checked in the new tree, files added to it included, as
    /// a saved state brings it back.
    fn install_tree(&mut self, tree: Arc<Tree>, map: &IdMap, extra_expanded: Option<usize>) {
        let n = tree.node_count();
        let (full, _) = saved::compact(&self.tree, &self.selection);
        let mut checked = map.carry(self.selection.as_bitset(), n);
        for folder in full.into_iter().filter_map(|folder| map.new_id(folder)) {
            if !tree.is_file(folder) {
                checked.insert_range(tree.subtree(folder));
            }
        }
        // Folder bits are dropped here, leaving the files.
        self.selection = Selection::from_bits(&tree, checked);
        self.expanded = map.carry(&self.expanded, n);
        if let Some(ix) = extra_expanded {
            self.expanded.insert(ix);
        }
        self.collapsed = map.carry(&self.collapsed, n);
        self.generation.fetch_add(1, Ordering::Relaxed);
        let (text, kind) = &self.requested;
        let visibility = filter(&tree, &Query::parse(text), *kind);
        self.order = DisplayOrder::new(&tree, self.sort);
        self.forget_gallery();
        if let Some((old_bits, _)) = self.hidden.take() {
            let mut carried = map.carry(&old_bits, n);
            let carried_dirs: Vec<usize> = carried
                .ones()
                .filter(|&ix| !tree.is_file(NodeId::from_index(ix)))
                .collect();
            for ix in carried_dirs {
                carried.insert_range(tree.subtree(NodeId::from_index(ix)));
            }
            if carried.count_ones(..) > 0 {
                self.selection.difference_with(&carried);
                let ranks = hidden_ranks(&tree, &visibility, &carried);
                self.hidden = Some((carried, ranks));
            }
            self.hidden_stamp = self.hidden_stamp.wrapping_add(1);
        }
        self.tree = tree;
        let (text, kind) = self.requested.clone();
        self.install(text, kind, visibility);
    }

    /// Shows a filter result for `text` and `kind`. A change of either
    /// reopens the folders closed under the previous filter.
    fn install(&mut self, text: String, kind: KindFilter, visibility: Visibility) {
        let applied = (text, kind);
        if applied != self.applied {
            self.collapsed.clear();
            self.applied = applied;
        }
        self.visibility = visibility;
        if let Some((bits, ranks)) = &mut self.hidden {
            *ranks = hidden_ranks(&self.tree, &self.visibility, bits);
        }
        self.rebuild_rows();
    }

    /// Redoes a Size sort that was made before the tree had sizes, once
    /// they are in. Every method that changes the view calls this first.
    fn catch_up(&mut self) {
        if self.order.is_stale(&self.tree) {
            self.order = DisplayOrder::new(&self.tree, self.sort);
            self.forget_gallery();
            self.rebuild_rows();
        }
    }

    /// Every folder's bit.
    fn all_folders(&self) -> FixedBitSet {
        let mut folders = FixedBitSet::with_capacity(self.tree.node_count());
        folders.insert_range(..);
        folders.difference_with(self.tree.files());
        folders
    }

    /// Rebuilds the rows from the open folders, the filter, hidden nodes, and the sort.
    fn rebuild_rows(&mut self) {
        let mut rows = std::mem::take(&mut self.rows);
        let (tree, order) = (&*self.tree, &self.order);
        let (visibility, expanded, collapsed, hidden) = (
            &self.visibility,
            &self.expanded,
            &self.collapsed,
            self.hidden.as_ref().map(|(bits, _)| bits),
        );
        if visibility.is_active() {
            flatten(
                tree,
                order,
                |id| visibility.is_visible(id) && !hidden.is_some_and(|h| h.contains(id.index())),
                |id| visibility.opens(id) && !collapsed.contains(id.index()),
                &mut rows,
            );
        } else {
            flatten(
                tree,
                order,
                |id| !hidden.is_some_and(|h| h.contains(id.index())),
                |id| expanded.contains(id.index()),
                &mut rows,
            );
        }
        self.rows = rows;
    }
}

fn hidden_ranks(tree: &Tree, visibility: &Visibility, bits: &FixedBitSet) -> Ranks {
    let universe = visibility.universe_files(tree).as_slice();
    let hidden = bits.as_slice();
    Ranks::new((0..hidden.len()).map(|w| hidden[w] & universe[w]))
}

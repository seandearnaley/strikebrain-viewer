//! [`RowView`]: everything one row of the tree view draws, in one call.

use super::Explorer;
use crate::{Check, Kind, NodeId};

/// One row of the tree view, from [`Explorer::row`]. Borrowed from the
/// explorer; nothing is allocated. The Size cell formats `size` with
/// [`crate::format_size`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowView<'a> {
    /// The node on this row.
    pub id: NodeId<'a>,
    /// Levels below the root: 1 for a top-level row, so the row is
    /// indented `depth - 1` steps.
    pub depth: u16,
    /// What the node is on disk.
    pub kind: Kind,
    /// The node's name.
    pub name: &'a str,
    /// The checkbox.
    pub check: Check,
    /// A whole directory can be checked once its files are indexed.
    pub checkable: bool,
    /// Whether the folder shows its children ([`Explorer::is_open`]).
    pub open: bool,
    /// Whether the row has a chevron ([`Explorer::can_open`]).
    pub can_open: bool,
    /// Bytes; a folder's is the sum of its files. `None` until the tree's
    /// sizes are read.
    pub size: Option<u64>,
    /// This node's share of its parent's size (or of the largest top-level
    /// folder in a multi-folder workspace), in basis points (`0..=10_000`).
    /// `None` when sizes are unavailable or the denominator is zero.
    pub size_bps: Option<u16>,
    /// The lowercase extension without its dot; `""` for folders and for
    /// names without one.
    pub ext: &'a str,
}

impl Explorer {
    /// Everything row `index` of [`Explorer::rows`] draws, or `None` past
    /// the last row.
    #[must_use]
    pub fn row(&self, index: usize) -> Option<RowView<'_>> {
        let id = *self.rows.get(index)?;
        let tree = &*self.tree;
        let size = tree.display_size(id);
        let size_bps = size.and_then(|bytes| size_share_bps(tree, id, bytes));
        Some(RowView {
            id,
            depth: tree.depth(id),
            kind: tree.kind(id),
            name: tree.name(id),
            check: self.check(id),
            checkable: self.can_check(id),
            open: self.is_open(id),
            can_open: self.can_open(id),
            size,
            size_bps,
            ext: tree.extension(id),
        })
    }
}

/// Computes `bytes / denominator` clamped to `0..=10_000` basis points.
fn size_share_bps(tree: &crate::Tree, id: NodeId, bytes: u64) -> Option<u16> {
    let parent = tree.parent(id)?;
    let denom = if tree.is_joined() && parent == NodeId::ROOT {
        let folders = tree.folders();
        if folders.len() < 2 {
            return None;
        }
        folders.filter_map(|top| tree.display_size(top)).max()?
    } else {
        tree.display_size(parent)?
    };
    if denom == 0 {
        return None;
    }
    let bps = (u128::from(bytes) * 10_000) / u128::from(denom);
    u16::try_from(bps.min(10_000)).ok()
}

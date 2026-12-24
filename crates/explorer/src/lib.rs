//! The explorer engine: tree, scan, selection, filter, sort, rows and
//! content kinds.

use std::fmt;
use std::marker::PhantomData;

mod bits;
mod content;
mod explorer;
mod filter;
mod parallel;
mod remap;
mod rows;
mod scan;
mod selection;
mod sort;
mod storage;
mod tree;

pub use content::{
    AUDIO_EXTENSIONS, BINARY_EXTENSIONS, HEAD_LEN, IMAGE_EXTENSIONS, VIDEO_EXTENSIONS, Viewer,
    format_size, is_audio_extension, is_binary_extension, is_image_extension, is_video_extension,
    viewer_for,
};
pub use explorer::{
    Explorer, FilterJob, FilterResult, Gallery, RowView, SavedFolder, SavedSelection, ViewSnapshot,
};
pub use filter::{KindFilter, Query, Visibility, filter};
pub use fixedbitset::FixedBitSet;
pub use remap::IdMap;
pub use scan::{
    CacheMode, DirectoryOutline, ScanError, ScanOptions, canonical, changes_matter, read_sizes,
    remove_smb_cache, scan, scan_observed, scan_with_cache,
};
pub use selection::{Check, Selection};
pub use sort::{Direction, Sort, SortKey};
pub use storage::{
    ExtensionStat, HiddenBucket, HiddenFlags, SizeMetric, SizePair, StorageBuckets, StorageFilter,
    StorageId, StorageKind, StorageNode, StorageProgress, StorageReport, StorageSlice, TopFile,
    format_storage_size, scan_storage, scan_storage_progressive,
};
pub use tree::{HeldNode, Kind, Tree, TreeError, compare_names};

/// A position in one tree, while it is borrowed. [`Tree::hold`] keeps one for later.
/// ```compile_fail
/// fn keep(id: explorer::NodeId) -> Box<dyn std::any::Any> { Box::new(id) }
/// ```
/// ```
/// fn keep(node: explorer::HeldNode) -> Box<dyn std::any::Any> { Box::new(node) }
/// ```
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId<'tree>(u32, PhantomData<&'tree ()>);

impl fmt::Debug for NodeId<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("NodeId").field(&self.0).finish()
    }
}

impl NodeId<'_> {
    pub const ROOT: Self = Self::new(0);

    #[must_use]
    pub(crate) const fn new(raw: u32) -> Self {
        Self(raw, PhantomData)
    }

    pub(crate) fn from_index(i: usize) -> Self {
        Self::new(u32::try_from(i).expect("a tree holds fewer than u32::MAX nodes"))
    }

    pub(crate) const fn detach(self) -> NodeId<'static> {
        NodeId::new(self.0)
    }

    #[must_use]
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

#[cfg(test)]
mod tests {
    use super::NodeId;

    #[test]
    fn node_id_round_trips_its_index() {
        assert_eq!(NodeId::new(7).index(), 7);
        assert_eq!(NodeId::new(u32::MAX).index(), u32::MAX as usize);
    }

    #[test]
    fn the_root_is_id_zero() {
        assert_eq!(NodeId::ROOT.index(), 0);
    }
}

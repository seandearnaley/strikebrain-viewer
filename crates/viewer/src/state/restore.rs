//! Bringing a saved view back, and taking the view out for saving.
//!
//! A saved view applies in steps. Its filter and Show ignored apply before
//! any folder is scanned, so the first trees on screen are already filtered
//! and listed by the saved rules. The sort applies to the first tree. Each
//! folder's open folders and checks apply when that folder's first scan
//! lands. The file on the stage and the row at the top of the tree's scroll
//! apply once every folder is on screen; under a Size sort the rows reorder
//! once sizes are read, so the top row waits for them.

use std::path::{Path, PathBuf};

use explorer::{CacheMode, Explorer, SavedFolder, SortKey};
use gpui_kit::Context;

use super::history::Record;
use super::{AppState, StageView, StateEvent};
use crate::persist::{FolderSnapshot, SavedView, SnapshotView};

/// The parts of a saved view that wait for the folders to land; empty for
/// a launch with no saved view, which settles at the top.
#[derive(Clone, Debug, Default)]
pub(super) struct Pending {
    current: Option<PathBuf>,
    top_row: Option<PathBuf>,
    view: StageView,
}

impl AppState {
    /// Takes the filter and the rules of `view`, which apply from the first
    /// scan, and keeps what waits for the folders. Returns each folder's
    /// part, to wait for its folder.
    pub(super) fn take_view(&mut self, view: SavedView) -> Vec<SavedFolder> {
        self.query = view.query;
        self.kind = view.kind;
        self.show_ignored = view.show_ignored;
        self.sort = view.sort;
        self.folder_layout = view.folder_layout;
        if let Some(size) = view.tile_size {
            self.tile_size = super::clamp_tile_size(size);
        }
        self.tile_crop = view.tile_crop;
        self.restore = Some(Pending {
            current: view.current,
            top_row: view.top_row,
            view: view.view,
        });
        view.folders
    }

    /// What of a view the person may choose before a launch is planned.
    pub(super) fn chosen(&self) -> SavedView {
        SavedView {
            show_ignored: self.show_ignored,
            query: self.query.clone(),
            kind: self.kind,
            sort: self.sort,
            folder_layout: self.folder_layout,
            tile_size: Some(self.tile_size),
            tile_crop: self.tile_crop,
            ..SavedView::default()
        }
    }

    /// Takes `view` as [`AppState::take_view`] does, but for what was chosen
    /// since `before`, and shows a tree already on screen that way.
    pub(super) fn take_view_keeping_choices(
        &mut self,
        before: &SavedView,
        view: &SavedView,
        cx: &mut Context<Self>,
    ) -> Vec<SavedFolder> {
        let now = self.chosen();
        let waiting = self.take_view(view.keeping_changes(before, &now));
        self.set_sort(self.sort, cx);
        if (&self.query, self.kind) != (&now.query, now.kind) {
            self.start_filter(cx);
            cx.emit(StateEvent::FilterSynced);
        }
        if self.show_ignored != now.show_ignored {
            self.rescan_all(CacheMode::Validate, cx);
        }
        waiting
    }

    /// The explorer the first tree joins: with the sort, saved or last
    /// chosen, and the filter asked for.
    pub(super) fn new_explorer(&self) -> Explorer {
        let mut explorer = Explorer::empty();
        explorer.set_sort(self.sort);
        if self.filter_asked() {
            explorer.set_filter(&self.query, self.kind);
        }
        explorer
    }

    /// One folder's saved part, onto the tree on screen.
    pub(super) fn restore_folder(&mut self, saved: &SavedFolder) {
        if let Some(explorer) = self.explorer.as_mut() {
            explorer.restore_folder(saved);
        }
        self.selection_changed();
    }

    /// After a folder landed or left: once every folder is on screen, what
    /// a saved view waits with applies, and a top row waiting for sizes
    /// shows once they are in. Either way the views hear that the rows
    /// were rebuilt. Once every folder is on screen, what the stage shows
    /// replaces the history's step: a launch's saved file or gallery is
    /// its first, unless files asked for show in its place next.
    pub(super) fn landed(&mut self, cx: &mut Context<Self>) {
        if self.has_pending_opens() || self.folders.iter().any(|folder| !folder.shown) {
            return self.rows_replaced(cx);
        }
        if let Some(pending) = self.restore.take() {
            self.finish_restore(pending, cx);
        } else {
            let sized = self
                .explorer
                .as_ref()
                .is_some_and(|explorer| explorer.tree().has_sizes());
            match self.restore_top.take_if(|_| sized) {
                Some(top) => self.show_saved_top(Some(&top), cx),
                None => self.rows_replaced(cx),
            }
        }
        // Files asked for record their own step as they show; the saved
        // view they replace is never on screen.
        if !self.asked_files_show_next() {
            self.record(Record::Replace);
        }
    }

    /// Applies the sort, the file on the stage, the stage's view and the
    /// top row of a saved view once every folder is on screen. A file on
    /// the stage that is gone gives way to the first checked file; the
    /// gallery comes back only while two or more files are checked.
    fn finish_restore(&mut self, pending: Pending, cx: &mut Context<Self>) {
        let Some(explorer) = self.explorer.as_mut() else {
            return self.rows_replaced(cx);
        };
        let tree = explorer.tree();
        let current = pending
            .current
            .as_deref()
            .and_then(|path| tree.find_abs(path))
            .filter(|&id| {
                if pending.view == StageView::Folder {
                    tree.kind(id).is_folder()
                } else {
                    tree.is_file(id)
                }
            });
        let waits_for_sizes = self.sort.key == SortKey::Size && !tree.has_sizes();
        if current.is_some() {
            self.current = current.map(|id| tree.hold(id));
            if matches!(pending.view, StageView::Folder | StageView::FolderFile) {
                self.view = pending.view;
            }
        }
        self.selection_changed();
        self.restore_view(pending.view, cx);
        if waits_for_sizes {
            self.restore_top = pending.top_row;
            self.rows_replaced(cx);
        } else {
            self.show_saved_top(pending.top_row.as_deref(), cx);
        }
    }

    /// Scrolls the saved top row to the top of the tree, with keyboard
    /// focus on it, and tells the views the rows were rebuilt. With no
    /// saved top row, or one that is gone, the first row: a launch starts
    /// at the top.
    pub(super) fn show_saved_top(&mut self, top: Option<&Path>, cx: &mut Context<Self>) {
        let found = self.explorer.as_ref().and_then(|explorer| {
            let saved = top.and_then(|top| {
                let id = explorer.tree().find_abs(top)?;
                Some((id, explorer.row_of(id)?))
            });
            let (id, row) = saved.or_else(|| Some((*explorer.rows().first()?, 0)))?;
            Some((explorer.tree().hold(id), row))
        });
        if let Some((node, row)) = found {
            self.set_focus(node, row);
        }
        self.rows_replaced(cx);
        if let Some((_, row)) = found {
            cx.emit(StateEvent::TopRow(row));
        }
    }

    /// The view to save, with the row at the top of the tree's scroll.
    /// Cheap: the open folders and the checks of the tree on screen are
    /// copied as bit sets and named later, off the UI thread. A folder not
    /// on screen as it was seen saves the view waiting for it; one still
    /// scanning for the first time, or never read, saves as open, as it
    /// will show. A tree built in memory has no folder to save, and a file
    /// opened on its own is not saved.
    pub(crate) fn take_snapshot(&self) -> SnapshotView {
        let explorer = self.explorer.as_ref();
        let on_disk = |path: PathBuf| path.is_absolute().then_some(path);
        let pending = self.restore.as_ref();
        let top_row = self
            .restore_top
            .clone()
            .or_else(|| pending.and_then(|pending| pending.top_row.clone()))
            .or_else(|| {
                let tree = explorer?.tree();
                on_disk(tree.abs_path(tree.node(self.top_row()?.1)?))
            });
        let current = match (explorer, self.current) {
            (Some(explorer), Some(node)) => {
                let tree = explorer.tree();
                tree.node(node).and_then(|id| on_disk(tree.abs_path(id)))
            }
            _ => pending.and_then(|pending| pending.current.clone()),
        };
        let sort = self.sort;
        let view = pending.map_or(self.view, |pending| pending.view);
        let mut folders: Vec<FolderSnapshot> = self
            .folders
            .iter()
            // Files opened on their own last for the session.
            .filter(|folder| !folder.file)
            .flat_map(|folder| {
                let own = match &folder.waiting {
                    Some(waiting) => FolderSnapshot::Waiting(waiting.clone()),
                    None if folder.error.is_none()
                        && (folder.shown || self.folder_node(&folder.path).is_some()) =>
                    {
                        FolderSnapshot::Live(folder.path.clone())
                    }
                    // Still to be scanned, or never read: open, as it will show.
                    None => FolderSnapshot::Waiting(as_added(&folder.path)),
                };
                // Folders asked for inside it, which its scan may not list.
                let inside = folder.asked_inside.iter().map(|inside| {
                    let saved = inside.saved.clone();
                    FolderSnapshot::Waiting(saved.unwrap_or_else(|| as_added(&inside.path)))
                });
                std::iter::once(own).chain(inside).collect::<Vec<_>>()
            })
            .collect();
        for waiting in self.pending_opens.waiting_folders() {
            let already = self.folders.iter().any(|f| f.path == waiting.path);
            if !already {
                folders.push(FolderSnapshot::Waiting(waiting.clone()));
            }
        }
        let live = folders
            .iter()
            .any(|folder| matches!(folder, FolderSnapshot::Live(_)));
        let live = explorer.filter(|_| live).map(Explorer::snapshot);
        if let Some(saved) = &self.pending_opens.launch_view {
            // The launch has yet to show any of it.
            return SnapshotView {
                live,
                folders,
                rest: SavedView {
                    folders: Vec::new(),
                    ..saved.clone()
                },
            };
        }
        SnapshotView {
            live,
            folders,
            rest: SavedView {
                folders: Vec::new(),
                show_ignored: self.show_ignored,
                current,
                query: self.query.clone(),
                kind: self.kind,
                sort,
                top_row,
                view,
                folder_layout: self.folder_layout,
                tile_size: ((self.tile_size - super::TILE_SIZE_DEFAULT).abs() >= 0.5)
                    .then_some(self.tile_size),
                tile_crop: self.tile_crop,
            },
        }
    }
}

/// A folder's part of a view when it has none saved: open.
fn as_added(path: &Path) -> SavedFolder {
    SavedFolder {
        path: path.to_owned(),
        open: vec![String::new()],
        ..SavedFolder::default()
    }
}

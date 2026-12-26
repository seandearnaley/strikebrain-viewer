use std::path::{Path, PathBuf};

use explorer::{CacheMode, HeldNode};
use gpui_kit::{Context, EventEmitter};

use crate::file_ops::{
    ClipboardBackend, FileClipboard, FileClipboardOp, TrashBackend, UndoEntry,
    write_os_clipboard_files,
};

use super::AppState;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FileOpRequest {
    Copy(Vec<PathBuf>),
    Cut(Vec<PathBuf>),
    Paste {
        dest_dir: PathBuf,
        force_move: bool,
    },
    Transfer {
        sources: Vec<PathBuf>,
        dest_dir: PathBuf,
        is_move: bool,
    },
    MoveTo(Vec<PathBuf>),
    Trash(Vec<PathBuf>),
    Rename(PathBuf),
    CommitRename {
        path: PathBuf,
        new_name: String,
    },
    NewFolder(PathBuf),
}

impl EventEmitter<FileOpRequest> for AppState {}

impl AppState {
    #[must_use]
    pub(crate) fn file_clipboard(&self) -> Option<&FileClipboard> {
        self.file_clipboard.as_ref()
    }

    #[must_use]
    pub(crate) fn is_path_cut(&self, path: &Path) -> bool {
        self.file_clipboard
            .as_ref()
            .is_some_and(|clip| clip.is_cut(path))
    }

    #[must_use]
    pub(crate) fn trash_backend(&self) -> &TrashBackend {
        &self.trash_backend
    }

    #[must_use]
    pub(crate) fn has_non_top_level_selected(&self) -> bool {
        let Some(explorer) = self.explorer.as_ref() else {
            return false;
        };
        let tree = explorer.tree();
        explorer
            .gallery()
            .any(|id| !self.is_top_level_path(&tree.abs_path(id)))
    }

    #[must_use]
    pub(crate) fn recent_move_destinations(&self) -> &[PathBuf] {
        &self.recent_move_destinations
    }

    #[must_use]
    pub(crate) fn open_folder_roots(&self) -> Vec<PathBuf> {
        self.folders
            .iter()
            .filter(|folder| !folder.file)
            .map(|folder| folder.path.clone())
            .collect()
    }

    pub(crate) fn record_move_destination(&mut self, dest: PathBuf) {
        const MAX_RECENT_MOVE_DESTINATIONS: usize = 8;
        self.recent_move_destinations.retain(|p| p != &dest);
        self.recent_move_destinations.insert(0, dest);
        self.recent_move_destinations
            .truncate(MAX_RECENT_MOVE_DESTINATIONS);
    }

    #[must_use]
    pub(crate) fn shows_compare(&self) -> bool {
        self.compare_items.len() >= 2
    }

    #[must_use]
    pub(crate) fn compare_items(&self) -> &[PathBuf] {
        &self.compare_items
    }

    #[must_use]
    pub(crate) const fn compare_total(&self) -> usize {
        self.compare_total
    }

    pub(crate) fn clear_compare_silently(&mut self) {
        self.compare_items.clear();
        self.compare_total = 0;
    }

    pub(crate) fn open_compare(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) -> bool {
        if self.presenting {
            return false;
        }
        let tree = self.explorer.as_ref().map(explorer::Explorer::tree);
        let mut seen = std::collections::HashSet::new();
        let mut unique = Vec::with_capacity(crate::stage::compare::MAX_COMPARE_PANES);
        let mut total = 0usize;
        for path in paths {
            if !path.is_absolute() {
                continue;
            }
            let is_file = match tree.and_then(|t| t.find_abs(&path)) {
                Some(id) => tree.is_some_and(|t| t.is_file(id)),
                None => !path.is_dir(),
            };
            if is_file && seen.insert(path.clone()) {
                total += 1;
                if unique.len() < crate::stage::compare::MAX_COMPARE_PANES {
                    unique.push(path);
                }
            }
        }
        if total < 2 {
            return false;
        }
        self.clear_follow();
        self.compare_items = unique;
        self.compare_total = total;
        if self.view == super::StageView::Search {
            self.view = if self.gallery_len() >= 2 {
                super::StageView::Gallery
            } else {
                super::StageView::File
            };
        }
        cx.notify();
        true
    }

    pub(crate) fn close_compare(&mut self, cx: &mut Context<Self>) {
        if !self.compare_items.is_empty() {
            self.clear_compare_silently();
            cx.notify();
        }
    }

    pub(crate) fn open_compare_winner(&mut self, path: &Path, cx: &mut Context<Self>) {
        self.clear_compare_silently();
        self.open_search_hit(path, None, None, None, false, cx);
    }

    pub(crate) fn prune_missing_compare_items(&mut self, cx: &mut Context<Self>) {
        if self.compare_items.is_empty() {
            return;
        }
        let before = self.compare_items.len();
        self.compare_items
            .retain(|path| crate::file_ops::path_exists_no_follow(path));
        if self.compare_items.len() == before {
            return;
        }
        self.compare_total = self.compare_total.min(self.compare_items.len());
        if self.compare_items.len() == 1 {
            let winner = self.compare_items.remove(0);
            self.compare_total = 0;
            self.open_search_hit(&winner, None, None, None, false, cx);
        } else if self.compare_items.is_empty() {
            self.compare_total = 0;
            cx.notify();
        } else {
            cx.notify();
        }
    }

    pub(crate) fn set_file_clipboard(
        &mut self,
        op: FileClipboardOp,
        paths: &[PathBuf],
        cx: &mut Context<Self>,
    ) -> bool {
        let provisional = FileClipboard::new(op, paths, None, 0);
        if provisional.is_empty() {
            return false;
        }
        if op == FileClipboardOp::Copy && self.clipboard_backend == ClipboardBackend::System {
            let _wrote = write_os_clipboard_files(&provisional.paths);
        }
        let os_snapshot = cx.read_from_clipboard().and_then(|item| {
            let ext: Vec<PathBuf> = item
                .entries()
                .iter()
                .filter_map(|entry| match entry {
                    gpui_kit::ClipboardEntry::ExternalPaths(ext) => {
                        Some(ext.paths().iter().cloned())
                    }
                    _ => None,
                })
                .flatten()
                .filter(|path| path.is_absolute())
                .collect();
            (!ext.is_empty()).then_some(ext)
        });
        self.clipboard_generation = self.clipboard_generation.wrapping_add(1);
        let clip = FileClipboard::new(
            op,
            &provisional.paths,
            os_snapshot,
            self.clipboard_generation,
        );
        self.file_clipboard = Some(clip);
        cx.notify();
        true
    }

    pub(crate) fn clear_cut_clipboard(&mut self, cx: &mut Context<Self>) -> bool {
        if self
            .file_clipboard
            .as_ref()
            .is_some_and(|clip| clip.op == FileClipboardOp::Cut)
        {
            self.file_clipboard = None;
            cx.notify();
            true
        } else {
            false
        }
    }

    pub(crate) fn clear_file_clipboard_if_generation(
        &mut self,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        if self
            .file_clipboard
            .as_ref()
            .is_some_and(|clip| clip.generation() == generation)
        {
            self.file_clipboard = None;
            cx.notify();
        }
    }

    pub(crate) fn push_undo_entry(&mut self, entry: UndoEntry, cx: &mut Context<Self>) {
        self.undo_stack.push(entry);
        cx.notify();
    }

    pub(crate) fn pop_undo_entry(&mut self, cx: &mut Context<Self>) -> Option<UndoEntry> {
        let entry = self.undo_stack.pop();
        if entry.is_some() {
            cx.notify();
        }
        entry
    }

    pub(crate) fn request_file_op(request: FileOpRequest, cx: &mut Context<Self>) {
        cx.emit(request);
    }

    #[must_use]
    pub(crate) fn is_top_level_path(&self, path: &Path) -> bool {
        self.folders.iter().any(|folder| folder.path == path)
    }

    #[must_use]
    pub(crate) fn has_standalone_files(&self) -> bool {
        self.folders.iter().any(|folder| folder.file)
    }

    pub(crate) fn refresh_affected_paths(
        &mut self,
        paths: &[PathBuf],
        focus_path: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        if let Some(target) = focus_path {
            self.pending_focus_path = Some(target);
        }
        let mut keys_to_scan = Vec::new();
        let mut missing_standalone: Vec<HeldNode> = Vec::new();
        for folder in &self.folders {
            let affected = paths.iter().any(|p| {
                folder.holds(p)
                    || p.parent().is_some_and(|parent| folder.holds(parent))
                    || p == &folder.path
            });
            if !affected {
                continue;
            }
            if folder.file && !crate::file_ops::path_exists_no_follow(&folder.path) {
                if let Some(node) = self.folder_node(&folder.path) {
                    missing_standalone.push(node);
                }
            } else {
                keys_to_scan.push(folder.key);
            }
        }
        for node in missing_standalone {
            self.remove_folder(node, cx);
        }
        for key in keys_to_scan {
            self.start_scan(key, CacheMode::Rebuild, cx);
        }
        self.prune_missing_compare_items(cx);
    }

    pub(crate) fn set_pending_inline_rename(&mut self, path: PathBuf) {
        self.pending_inline_rename = Some(path);
    }

    pub(crate) fn take_pending_inline_rename(&mut self) -> Option<PathBuf> {
        self.pending_inline_rename.take()
    }

    pub(crate) fn reveal_path_for_rename(
        &mut self,
        path: &Path,
        cx: &mut Context<Self>,
    ) -> Option<(usize, bool)> {
        let explorer = self.explorer.as_mut()?;
        let tree = std::sync::Arc::clone(explorer.tree());
        let id = tree.find_abs(path)?;
        let is_dir = tree.kind(id) == explorer::Kind::Dir;
        let row = explorer.reveal(id)?;
        let held = tree.hold(id);
        self.set_focus(held, row);
        cx.notify();
        Some((row, is_dir))
    }

    pub(super) fn settle_pending_focus_path(
        &mut self,
        scanned_root: &Path,
        cx: &mut Context<Self>,
    ) {
        if let Some(target) = self.pending_focus_path.clone() {
            let mut revealed = false;
            if let Some(explorer) = self.explorer.as_mut() {
                let tree = std::sync::Arc::clone(explorer.tree());
                if let Some(id) = tree.find_abs(&target)
                    && let Some(row) = explorer.reveal(id)
                {
                    let held = tree.hold(id);
                    self.set_focus(held, row);
                    revealed = true;
                }
            }
            if revealed
                || target.starts_with(scanned_root)
                || !self
                    .folders
                    .iter()
                    .any(|folder| !folder.file && folder.holds(&target))
            {
                self.pending_focus_path = None;
            }
        }
        if let Some(target) = self.pending_inline_rename.clone() {
            if self.node_on_disk(&target).is_some() {
                cx.emit(super::StateEvent::InlineRenamePending);
            } else if target.starts_with(scanned_root)
                || !self
                    .folders
                    .iter()
                    .any(|folder| !folder.file && folder.holds(&target))
            {
                self.pending_inline_rename = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Launch;
    use gpui_kit::{AppContext as _, TestAppContext};

    #[gpui_kit::test]
    fn clipboard_clear_only_clears_matching_generation(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = cx.new(|cx| AppState::new(Launch::Empty, cx));
        let first = dir.path().join("first.txt");
        let second = dir.path().join("second.txt");

        state.update(cx, |s, cx| {
            assert!(s.set_file_clipboard(FileClipboardOp::Cut, std::slice::from_ref(&first), cx));
            let gen1 = s.file_clipboard().unwrap().generation();
            assert!(s.set_file_clipboard(FileClipboardOp::Cut, std::slice::from_ref(&second), cx));
            let gen2 = s.file_clipboard().unwrap().generation();
            assert_ne!(gen1, gen2);

            s.clear_file_clipboard_if_generation(gen1, cx);
            assert_eq!(s.file_clipboard().unwrap().paths, vec![second.clone()]);

            s.clear_file_clipboard_if_generation(gen2, cx);
            assert!(s.file_clipboard().is_none());
        });
    }

    #[gpui_kit::test]
    fn storyboard_gallery_order_survives_folder_rescan(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let a = root.join("a.txt");
        let b = root.join("b.txt");
        let c = root.join("c.txt");
        std::fs::write(&a, "a").unwrap();
        std::fs::write(&b, "b").unwrap();
        std::fs::write(&c, "c").unwrap();

        let state = cx.new(|cx| AppState::new(Launch::Folders(vec![root.clone()]), cx));
        cx.run_until_parked();

        let desired = vec![c.clone(), a.clone(), b.clone()];
        state.update(cx, |s, cx| {
            s.open_storyboard_gallery(&desired, cx);
        });
        cx.run_until_parked();

        std::fs::write(root.join("d.txt"), "d").unwrap();
        state.update(cx, AppState::refresh);
        cx.run_until_parked();

        let live_paths: Vec<PathBuf> = state.read_with(cx, |s, _| {
            let tree = s.explorer().unwrap().tree();
            s.gallery_order_live()
                .expect("storyboard order survives rescan")
                .into_iter()
                .filter_map(|held| tree.node(held).map(|id| tree.abs_path(id)))
                .collect()
        });
        assert_eq!(live_paths, desired);
    }
}

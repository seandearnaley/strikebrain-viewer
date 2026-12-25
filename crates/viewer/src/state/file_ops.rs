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
    Paste { dest_dir: PathBuf, force_move: bool },
    Trash(Vec<PathBuf>),
    Rename(PathBuf),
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
    pub(crate) fn undo_file_op_label(&self) -> Option<String> {
        self.undo_stack.peek_label()
    }

    pub(crate) fn set_file_clipboard(
        &mut self,
        op: FileClipboardOp,
        paths: &[PathBuf],
        cx: &mut Context<Self>,
    ) -> bool {
        let clip = FileClipboard::new(op, paths);
        if clip.is_empty() {
            return false;
        }
        if op == FileClipboardOp::Copy && self.clipboard_backend == ClipboardBackend::System {
            let _wrote = write_os_clipboard_files(&clip.paths);
        }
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

    pub(crate) fn clear_file_clipboard(&mut self, cx: &mut Context<Self>) {
        if self.file_clipboard.take().is_some() {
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
    }

    pub(super) fn settle_pending_focus_path(&mut self) {
        let Some(target) = self.pending_focus_path.clone() else {
            return;
        };
        let Some(explorer) = self.explorer.as_mut() else {
            return;
        };
        let tree = std::sync::Arc::clone(explorer.tree());
        let Some(id) = tree.find_abs(&target) else {
            return;
        };
        if let Some(row) = explorer.reveal(id) {
            let held = tree.hold(id);
            self.set_focus(held, row);
            self.pending_focus_path = None;
        }
    }
}

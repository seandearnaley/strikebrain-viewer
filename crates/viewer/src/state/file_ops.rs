use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use explorer::{CacheMode, HeldNode, IdMap, NodeId};
use gpui_kit::{Context, EventEmitter, SharedString, Task};

use crate::explorer_panel::grouped;
use crate::file_ops::{
    ClipboardBackend, FileClipboard, FileClipboardOp, TrashBackend, UndoEntry, UndoId,
    display_name, write_os_clipboard_files,
};

use super::{AppState, StageView, StateEvent};

pub const SLOW_DELETE: Duration = Duration::from_millis(200);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DeleteVerb {
    Trash,
    Permanent,
}

pub(super) struct PendingDelete {
    id: u64,
    verb: DeleteVerb,
    paths: HashSet<PathBuf>,
    saved_checks: Vec<PathBuf>,
    saved_compare: Option<(Vec<PathBuf>, usize)>,
    auto_compare: Option<Vec<PathBuf>>,
    saved_stage: Option<(PathBuf, StageView)>,
    auto_stage: Option<HeldNode>,
    auto_view: (StageView, bool),
    saved_focus: Option<PathBuf>,
    auto_focus: Option<HeldNode>,
    slow: bool,
    _slow_task: Task<()>,
}

impl PendingDelete {
    pub(super) fn carry(&mut self, map: &IdMap) {
        for node in [&mut self.auto_stage, &mut self.auto_focus] {
            *node = node.and_then(|held| map.get(held));
        }
    }
}

pub(super) struct CompletedDelete {
    paths: HashSet<PathBuf>,
    root_gens: Vec<(PathBuf, u64)>,
}

fn path_within_any(path: &Path, roots: &HashSet<PathBuf>) -> bool {
    path.ancestors().any(|above| roots.contains(above))
}

fn format_delete_activity(ops: &[&PendingDelete]) -> Option<SharedString> {
    if ops.is_empty() {
        return None;
    }
    let total: usize = ops.iter().map(|op| op.paths.len()).sum();
    if total == 0 {
        return None;
    }
    let all_trash = ops.iter().all(|op| op.verb == DeleteVerb::Trash);
    let all_perm = ops.iter().all(|op| op.verb == DeleteVerb::Permanent);
    if total == 1
        && let Some(path) = ops.iter().find_map(|op| op.paths.iter().next())
    {
        let name = display_name(path);
        let text = if all_trash {
            format!("Moving '{name}' to Trash…")
        } else if all_perm {
            format!("Deleting '{name}'…")
        } else {
            format!("Removing '{name}'…")
        };
        return Some(text.into());
    }
    let count = grouped(total);
    let text = if all_trash {
        format!("Moving {count} items to Trash…")
    } else if all_perm {
        format!("Deleting {count} items…")
    } else {
        format!("Removing {count} items…")
    };
    Some(text.into())
}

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
        let mut seen = HashSet::new();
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
        self.forget_pending_jump();
        self.compare_items = unique;
        self.compare_total = total;
        if self.view == StageView::Search {
            self.view = if self.gallery_len() >= 2 {
                StageView::Gallery
            } else {
                StageView::File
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

    pub(crate) fn rename_compare_items(&mut self, from: &Path, to: &Path) {
        for path in &mut self.compare_items {
            if let Ok(inside) = path.strip_prefix(from) {
                *path = if inside.as_os_str().is_empty() {
                    to.to_owned()
                } else {
                    to.join(inside)
                };
            }
        }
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

    pub(crate) fn keep_in_file_clipboard(
        &mut self,
        left: &[PathBuf],
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        if let Some(clip) = self
            .file_clipboard
            .take_if(|clip| clip.generation() == generation)
        {
            self.file_clipboard = clip.with_only(left);
            cx.notify();
        }
    }

    pub(crate) fn push_undo_entry(&mut self, entry: UndoEntry, cx: &mut Context<Self>) -> UndoId {
        cx.notify();
        self.undo_stack.push(entry)
    }

    #[must_use]
    pub(crate) fn peek_undo_entry(&self, id: Option<UndoId>) -> Option<&UndoEntry> {
        self.undo_stack.peek(id)
    }

    pub(crate) fn take_undo_entry(
        &mut self,
        id: Option<UndoId>,
        cx: &mut Context<Self>,
    ) -> Option<(UndoId, UndoEntry)> {
        let taken = self.undo_stack.take(id);
        if taken.is_some() {
            cx.notify();
        }
        taken
    }

    pub(crate) fn put_back_undo_entry(
        &mut self,
        id: UndoId,
        entry: UndoEntry,
        cx: &mut Context<Self>,
    ) {
        self.undo_stack.put_back(id, entry);
        cx.notify();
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
    ) -> (Vec<(PathBuf, u64)>, u64) {
        if let Some(target) = focus_path {
            self.pending_focus_path = Some(target);
        }
        self.mutation_rev += 1;
        let rev = self.mutation_rev;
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
                keys_to_scan.push((folder.key, folder.path.clone(), folder.file));
            }
        }
        for node in missing_standalone {
            self.remove_folder(node, cx);
        }
        let mut started = Vec::new();
        for (key, root, is_file) in keys_to_scan {
            self.start_scan_for_mutation(key, CacheMode::Rebuild, Some(rev), cx);
            if !is_file && let Some(folder) = self.folder(key) {
                started.push((root, folder.generation));
            }
        }
        self.prune_missing_compare_items(cx);
        (started, rev)
    }

    #[must_use]
    pub(crate) fn deleted_rev(&self) -> u64 {
        self.deleted_rev
    }

    #[must_use]
    pub(crate) fn last_listed_mutation_rev(&self, root: &Path) -> Option<u64> {
        self.last_listed_mutation.get(root).copied()
    }

    #[must_use]
    pub(crate) fn deleted_paths(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for op in &self.in_flight_deletes {
            out.extend(op.paths.iter().cloned());
        }
        for op in &self.completed_deletes {
            out.extend(op.paths.iter().cloned());
        }
        out.sort();
        out.dedup();
        out
    }

    #[must_use]
    pub(crate) fn is_path_deleted(&self, path: &Path) -> bool {
        self.in_flight_deletes
            .iter()
            .any(|op| path_within_any(path, &op.paths))
            || self
                .completed_deletes
                .iter()
                .any(|op| path_within_any(path, &op.paths))
    }

    #[must_use]
    pub(crate) fn is_path_deleting(&self, path: &Path) -> bool {
        self.in_flight_deletes
            .iter()
            .any(|op| path_within_any(path, &op.paths))
    }

    #[must_use]
    pub(crate) fn has_slow_delete(&self) -> bool {
        self.in_flight_deletes.iter().any(|op| op.slow)
    }

    #[must_use]
    pub(crate) fn active_delete_activity_for(&self, root: Option<&Path>) -> Option<SharedString> {
        let slow: Vec<&PendingDelete> = self
            .in_flight_deletes
            .iter()
            .filter(|op| {
                op.slow && root.is_none_or(|r| op.paths.iter().any(|p| p == r || p.starts_with(r)))
            })
            .collect();
        format_delete_activity(&slow)
    }

    pub(crate) fn begin_optimistic_delete(
        &mut self,
        paths: Vec<PathBuf>,
        verb: DeleteVerb,
        cx: &mut Context<Self>,
    ) -> u64 {
        let paths: HashSet<PathBuf> = paths.into_iter().collect();
        let op_id = self.next_delete_op_id;
        self.next_delete_op_id = self.next_delete_op_id.wrapping_add(1);

        let saved_checks = self.explorer.as_ref().map_or_else(Vec::new, |explorer| {
            let tree = explorer.tree();
            explorer
                .gallery()
                .map(|id| tree.abs_path(id))
                .filter(|abs| path_within_any(abs, &paths))
                .collect()
        });
        let saved_stage = self.current_node().and_then(|(explorer, id)| {
            let abs = explorer.tree().abs_path(id);
            path_within_any(&abs, &paths).then_some((abs, self.view))
        });
        let saved_focus = self.explorer.as_ref().and_then(|explorer| {
            let tree = explorer.tree();
            let id = tree.node(self.focus?)?;
            let abs = tree.abs_path(id);
            path_within_any(&abs, &paths).then_some(abs)
        });
        let saved_compare = self
            .compare_items
            .iter()
            .any(|p| path_within_any(p, &paths))
            .then(|| (self.compare_items.clone(), self.compare_total));

        let slow_task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SLOW_DELETE).await;
            let _alive = this.update(cx, |this, cx| {
                if let Some(op) = this.in_flight_deletes.iter_mut().find(|op| op.id == op_id) {
                    op.slow = true;
                    cx.notify();
                }
            });
        });

        self.in_flight_deletes.push(PendingDelete {
            id: op_id,
            verb,
            paths: paths.clone(),
            saved_checks,
            saved_compare: saved_compare.clone(),
            auto_compare: None,
            saved_stage: saved_stage.clone(),
            auto_stage: None,
            auto_view: (self.view, self.presenting),
            saved_focus,
            auto_focus: None,
            slow: false,
            _slow_task: slow_task,
        });
        self.deleted_rev = self.deleted_rev.wrapping_add(1);
        self.sync_explorer_hidden_paths();

        let auto_compare = if saved_compare.is_some() {
            self.compare_items.retain(|p| !path_within_any(p, &paths));
            self.compare_total = self.compare_total.min(self.compare_items.len());
            if self.compare_items.len() == 1 {
                let winner = self.compare_items.remove(0);
                self.compare_total = 0;
                self.open_search_hit(&winner, None, None, None, false, cx);
            } else if self.compare_items.is_empty() {
                self.compare_total = 0;
            }
            Some(self.compare_items.clone())
        } else {
            None
        };
        if saved_stage.is_some() && !self.shows_compare() {
            self.step_away_from_hidden_current();
        }
        self.selection_changed();
        self.settle_focus();
        let (auto_stage, auto_focus) = (self.current, self.focus);
        let auto_view = (self.view, self.presenting);
        if let Some(op) = self.in_flight_deletes.iter_mut().find(|op| op.id == op_id) {
            op.auto_compare = auto_compare;
            op.auto_stage = auto_stage;
            op.auto_view = auto_view;
            op.auto_focus = auto_focus;
        }
        cx.emit(StateEvent::RowsReplaced);
        cx.notify();
        op_id
    }

    pub(crate) fn commit_optimistic_delete(
        &mut self,
        op_id: u64,
        succeeded: &[PathBuf],
        started_scans: &[(PathBuf, u64)],
        cx: &mut Context<Self>,
    ) {
        let Some(pos) = self.in_flight_deletes.iter().position(|op| op.id == op_id) else {
            return;
        };
        let pending = self.in_flight_deletes.remove(pos);
        let succeeded: HashSet<PathBuf> = succeeded.iter().cloned().collect();
        let failed: HashSet<PathBuf> = pending
            .paths
            .into_iter()
            .filter(|p| !path_within_any(p, &succeeded))
            .collect();

        if !succeeded.is_empty() {
            let root_gens: Vec<(PathBuf, u64)> = started_scans
                .iter()
                .filter(|(root, _)| {
                    succeeded.iter().any(|p| {
                        p == root
                            || p.starts_with(root)
                            || p.parent().is_some_and(|parent| parent.starts_with(root))
                    })
                })
                .cloned()
                .collect();
            if !root_gens.is_empty() {
                self.completed_deletes.push(CompletedDelete {
                    paths: succeeded,
                    root_gens,
                });
            }
        }

        self.deleted_rev = self.deleted_rev.wrapping_add(1);
        self.sync_explorer_hidden_paths();

        if !failed.is_empty() {
            let restore_checks: Vec<PathBuf> = pending
                .saved_checks
                .into_iter()
                .filter(|p| path_within_any(p, &failed) && !self.is_path_deleted(p))
                .collect();
            if !restore_checks.is_empty() {
                self.check_paths_in_folder(&restore_checks, cx);
            }
            let stage_unmoved = (self.current.is_none() || self.current == pending.auto_stage)
                && (self.view, self.presenting) == pending.auto_view;
            if let Some((saved_items, saved_total)) = pending.saved_compare
                && stage_unmoved
                && pending.auto_compare.as_deref() == Some(self.compare_items.as_slice())
                && saved_items.iter().any(|p| path_within_any(p, &failed))
            {
                let original_len = saved_items.len();
                let restored: Vec<PathBuf> = saved_items
                    .into_iter()
                    .filter(|p| !self.is_path_deleted(p))
                    .collect();
                if restored.len() >= 2 {
                    self.compare_total = if restored.len() == original_len {
                        saved_total
                    } else {
                        restored.len()
                    };
                    self.compare_items = restored;
                }
            }
            if let Some((saved_path, saved_view)) = pending.saved_stage
                && stage_unmoved
                && path_within_any(&saved_path, &failed)
                && !self.is_path_deleted(&saved_path)
                && let Some(node) = self.node_on_disk(&saved_path)
            {
                self.current = Some(node);
                self.view = saved_view;
            }
            if let Some(saved_focus_path) = pending.saved_focus
                && (self.focus.is_none() || self.focus == pending.auto_focus)
                && path_within_any(&saved_focus_path, &failed)
                && !self.is_path_deleted(&saved_focus_path)
                && let Some(explorer) = self.explorer.as_mut()
            {
                let tree = std::sync::Arc::clone(explorer.tree());
                if let Some(id) = tree.find_abs(&saved_focus_path)
                    && let Some(row) = explorer.row_of(id)
                {
                    let held = tree.hold(id);
                    self.set_focus(held, row);
                }
            }
        }

        self.selection_changed();
        self.settle_focus();
        cx.emit(StateEvent::RowsReplaced);
        cx.notify();
    }

    pub(crate) fn clear_optimistic_deleted_paths(
        &mut self,
        restored: &[PathBuf],
        cx: &mut Context<Self>,
    ) {
        if restored.is_empty() || self.completed_deletes.is_empty() {
            return;
        }
        let restored: HashSet<PathBuf> = restored.iter().cloned().collect();
        let mut changed = false;
        for entry in &mut self.completed_deletes {
            let before = entry.paths.len();
            entry.paths.retain(|p| !path_within_any(p, &restored));
            changed |= entry.paths.len() != before;
        }
        self.completed_deletes
            .retain(|entry| !entry.paths.is_empty());
        if changed {
            self.deleted_rev = self.deleted_rev.wrapping_add(1);
            self.sync_explorer_hidden_paths();
            self.settle_focus();
            cx.emit(StateEvent::RowsReplaced);
            cx.notify();
        }
    }

    pub(super) fn reconcile_deleted_after_scan(
        &mut self,
        scanned_root: &Path,
        generation: u64,
        readable: bool,
    ) {
        if readable && !self.completed_deletes.is_empty() {
            let mut changed = false;
            for entry in &mut self.completed_deletes {
                let before = entry.root_gens.len();
                entry
                    .root_gens
                    .retain(|(root, req_gen)| !(root == scanned_root && generation >= *req_gen));
                changed |= entry.root_gens.len() != before;
            }
            let before_len = self.completed_deletes.len();
            self.completed_deletes
                .retain(|entry| !entry.root_gens.is_empty());
            if changed || self.completed_deletes.len() != before_len {
                self.deleted_rev = self.deleted_rev.wrapping_add(1);
            }
        }
        self.sync_explorer_hidden_paths();
    }

    pub(super) fn drop_completed_deletes_for_root(&mut self, removed_root: &Path) {
        if self.completed_deletes.is_empty() {
            return;
        }
        let mut changed = false;
        for entry in &mut self.completed_deletes {
            let before = entry.root_gens.len();
            entry.root_gens.retain(|(root, _)| root != removed_root);
            changed |= entry.root_gens.len() != before;
        }
        self.completed_deletes
            .retain(|entry| !entry.root_gens.is_empty());
        if changed {
            self.deleted_rev = self.deleted_rev.wrapping_add(1);
        }
    }

    fn sync_explorer_hidden_paths(&mut self) {
        let paths = self.deleted_paths();
        if let Some(explorer) = self.explorer.as_mut() {
            explorer.set_hidden_paths(&paths);
        }
    }

    fn step_away_from_hidden_current(&mut self) {
        let Some(explorer) = self.explorer.as_ref() else {
            return;
        };
        let tree = explorer.tree();
        let Some(cur_id) = self.current.and_then(|held| tree.node(held)) else {
            return;
        };
        if !explorer.is_hidden(cur_id) {
            return;
        }
        let surviving_ancestor = |start: NodeId<'_>| {
            let mut cursor = tree.parent(start);
            while let Some(parent) = cursor.filter(|&p| p != NodeId::ROOT) {
                if !explorer.is_hidden(parent) {
                    return Some(tree.hold(parent));
                }
                cursor = tree.parent(parent);
            }
            None
        };
        match self.view {
            StageView::Folder => {
                self.current = surviving_ancestor(cur_id);
            }
            StageView::FolderFile => {
                if let Some(sib) = explorer
                    .sibling_file(cur_id, true)
                    .or_else(|| explorer.sibling_file(cur_id, false))
                {
                    self.current = Some(tree.hold(sib));
                } else {
                    self.current = surviving_ancestor(cur_id);
                    if self.current.is_some() {
                        self.view = StageView::Folder;
                    }
                }
            }
            StageView::File | StageView::Gallery => {
                if let Some(next) = explorer
                    .gallery_next(cur_id)
                    .or_else(|| explorer.gallery_previous(cur_id))
                    .or_else(|| explorer.sibling_file(cur_id, true))
                    .or_else(|| explorer.sibling_file(cur_id, false))
                {
                    self.current = Some(tree.hold(next));
                } else {
                    self.current = surviving_ancestor(cur_id);
                    if self.current.is_some() {
                        self.view = StageView::Folder;
                    }
                }
            }
            StageView::Search => {}
        }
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

    pub(crate) fn settle_pending_focus_path(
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
                cx.emit(StateEvent::InlineRenamePending);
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

    #[test]
    fn a_path_is_looked_up_with_the_folders_above_it_however_many_are_deleted() {
        let many = (0..60_000).map(|n| PathBuf::from(format!("/photos/{n}.jpg")));
        let many: HashSet<PathBuf> = many.chain([PathBuf::from("/trip")]).collect();
        assert!(many.iter().all(|path| path_within_any(path, &many)));
        assert!(path_within_any(Path::new("/trip/day/1.jpg"), &many));
        for other in ["/photos", "/trip.jpg", "/photos/1", "/"] {
            assert!(!path_within_any(Path::new(other), &many), "{other}");
        }
    }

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

            s.keep_in_file_clipboard(&[], gen1, cx);
            assert_eq!(s.file_clipboard().unwrap().paths, vec![second.clone()]);

            s.keep_in_file_clipboard(&[], gen2, cx);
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
        let with_the_new_file = [desired, vec![root.join("d.txt")]].concat();
        assert_eq!(live_paths, with_the_new_file);
    }

    #[gpui_kit::test]
    fn the_checked_gallery_shows_every_file_a_command_on_the_checks_takes(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let at = |name: &str| root.join(name);
        for name in ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"] {
            std::fs::write(at(name), name).unwrap();
        }
        let state = cx.new(|cx| AppState::new(Launch::Folders(vec![root.clone()]), cx));
        cx.run_until_parked();
        state.update(cx, |s, cx| {
            s.open_storyboard_gallery(&[at("c.txt"), at("a.txt"), at("b.txt")], cx);
            s.check_paths_in_folder(&[at("e.txt")], cx);
            s.view = StageView::Folder;
            let d = s.node_on_disk(&at("d.txt")).unwrap();
            s.toggle_tile_check(d, cx);
            let tree = s.explorer().unwrap().tree();
            let shown: Vec<PathBuf> = s
                .gallery_order_live()
                .unwrap()
                .into_iter()
                .map(|held| tree.abs_path(tree.node(held).unwrap()))
                .collect();
            let order = ["c.txt", "a.txt", "b.txt", "d.txt", "e.txt"].map(at);
            assert_eq!(shown, order);
            assert_eq!(s.selected_paths().len(), shown.len());
        });
    }

    #[gpui_kit::test]
    fn a_delete_that_fails_leaves_what_was_opened_since(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let at = |name: &str| root.join(name);
        for name in ["a.txt", "b.txt"] {
            std::fs::write(at(name), name).unwrap();
        }
        let state = cx.new(|cx| AppState::new(Launch::Folders(vec![root.clone()]), cx));
        cx.run_until_parked();
        let begin_in_compare = |s: &mut AppState, cx: &mut Context<AppState>| {
            s.open_compare(vec![at("a.txt"), at("b.txt")], cx);
            assert!(s.shows_compare());
            s.begin_optimistic_delete(vec![at("a.txt")], DeleteVerb::Trash, cx)
        };
        state.update(cx, |s, cx| {
            let op = begin_in_compare(s, cx);
            s.start_presenting(cx);
            assert!(s.is_presenting());
            s.commit_optimistic_delete(op, &[], &[], cx);
            assert!(!s.shows_compare(), "over a presentation");
            s.stop_presenting(cx);

            let op = begin_in_compare(s, cx);
            s.open_search(cx);
            s.commit_optimistic_delete(op, &[], &[], cx);
            assert!(!s.shows_compare(), "over a search");

            let a = s.node_on_disk(&at("a.txt")).unwrap();
            s.show(a, cx);
            let op = s.begin_optimistic_delete(vec![at("a.txt")], DeleteVerb::Trash, cx);
            s.open_search(cx);
            s.commit_optimistic_delete(op, &[], &[], cx);
            assert!(s.shows_search());
        });
    }

    #[gpui_kit::test]
    fn a_delete_that_fails_after_a_rescan_brings_back_what_was_open(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let (a, b) = (root.join("b1.txt"), root.join("b2.txt"));
        for path in [&a, &b] {
            std::fs::write(path, "x").unwrap();
        }
        let state = cx.new(|cx| AppState::new(Launch::Folders(vec![root.clone()]), cx));
        cx.run_until_parked();
        let shown = |s: &AppState| {
            let tree = s.explorer().unwrap().tree();
            let path = |held| Some(tree.abs_path(tree.node(held?)?));
            (path(s.current), path(s.focus), s.shows_compare())
        };
        for (compared, added) in [(false, "a1.txt"), (true, "a2.txt")] {
            let (op, before) = state.update(cx, |s, cx| {
                let node = s.node_on_disk(&a).unwrap();
                s.show(node, cx);
                let explorer = s.explorer().unwrap();
                let row = explorer.row_of(explorer.tree().node(node).unwrap());
                s.set_focus(node, row.unwrap());
                if compared {
                    assert!(s.open_compare(vec![a.clone(), b.clone()], cx));
                }
                let before = shown(s);
                let deleted = vec![a.clone()];
                (
                    s.begin_optimistic_delete(deleted, DeleteVerb::Trash, cx),
                    before,
                )
            });
            assert_eq!(before, (Some(a.clone()), Some(a.clone()), compared));
            std::fs::write(root.join(added), "new").unwrap();
            state.update(cx, AppState::refresh);
            cx.run_until_parked();
            state.update(cx, |s, cx| {
                assert!(s.node_on_disk(&root.join(added)).is_some());
                assert_ne!(shown(s), before);
                s.commit_optimistic_delete(op, &[], &[], cx);
                assert_eq!(shown(s), before);
            });
        }
    }

    #[gpui_kit::test]
    fn back_passes_over_a_file_on_its_way_out(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        for name in ["a.txt", "b.txt"] {
            std::fs::write(root.join(name), name).unwrap();
        }
        let state = cx.new(|cx| AppState::new(Launch::Folders(vec![root.clone()]), cx));
        cx.run_until_parked();
        state.update(cx, |s, cx| {
            for name in ["a.txt", "b.txt"] {
                let node = s.node_on_disk(&root.join(name)).unwrap();
                s.show(node, cx);
            }
            assert!(s.can_go_back());
            s.begin_optimistic_delete(vec![root.join("a.txt")], DeleteVerb::Trash, cx);
            assert!(!s.can_go_back());
        });
    }

    #[gpui_kit::test]
    fn moving_on_ends_the_rename_a_new_folder_asked_for(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        for name in ["a.txt", "b.txt"] {
            std::fs::write(root.join(name), name).unwrap();
        }
        let state = cx.new(|cx| AppState::new(Launch::Folders(vec![root.clone()]), cx));
        cx.run_until_parked();
        state.update(cx, |s, cx| {
            s.set_pending_inline_rename(root.join("Untitled Folder"));
            s.move_focus(crate::state::Motion::Down(1), cx);
            assert_eq!(s.take_pending_inline_rename(), None);
        });
    }

    #[gpui_kit::test]
    fn optimistic_delete_hides_items_tracks_slow_activity_and_restores_on_rollback(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let a = root.join("a.txt");
        let b = root.join("b.txt");
        let sub = root.join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(&a, "a").unwrap();
        std::fs::write(&b, "b").unwrap();
        std::fs::write(sub.join("deep.txt"), "d").unwrap();

        let state = cx.new(|cx| AppState::new(Launch::Folders(vec![root.clone()]), cx));
        cx.run_until_parked();

        state.update(cx, |s, cx| {
            s.expand_all(cx);
            s.check_paths_in_folder(&[a.clone(), b.clone()], cx);
            assert_eq!(s.selected_count(), 2);
        });

        let op_id = state.update(cx, |s, cx| {
            s.begin_optimistic_delete(vec![a.clone(), sub.clone()], DeleteVerb::Trash, cx)
        });
        state.read_with(cx, |s, _| {
            assert!(s.is_path_deleting(&a));
            assert!(s.is_path_deleting(&sub.join("deep.txt")));
            assert!(!s.is_path_deleting(&b));
            assert_eq!(s.selected_count(), 1);
            assert_eq!(s.explorer().unwrap().visible_file_count(), 1);
            assert_eq!(s.folder_activity(), None);
            assert!(!s.has_slow_delete());
        });

        cx.executor().advance_clock(SLOW_DELETE);
        cx.run_until_parked();
        state.read_with(cx, |s, _| {
            assert!(s.has_slow_delete());
            assert_eq!(
                s.folder_activity().as_deref(),
                Some("Moving 2 items to Trash…")
            );
        });

        state.update(cx, |s, cx| s.commit_optimistic_delete(op_id, &[], &[], cx));
        state.read_with(cx, |s, _| {
            assert!(!s.is_path_deleted(&a));
            assert!(!s.has_slow_delete());
            assert_eq!(s.folder_activity(), None);
            assert_eq!(s.selected_count(), 2);
            assert_eq!(s.explorer().unwrap().visible_file_count(), 3);
        });
    }

    #[gpui_kit::test]
    fn rollback_restores_failed_delete_into_surviving_multi_pane_compare(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let a = root.join("a.txt");
        let b = root.join("b.txt");
        let c = root.join("c.txt");
        for (p, body) in [(&a, "a"), (&b, "b"), (&c, "c")] {
            std::fs::write(p, body).unwrap();
        }
        let state = cx.new(|cx| AppState::new(Launch::Folders(vec![root]), cx));
        cx.run_until_parked();

        state.update(cx, |s, cx| {
            assert!(s.open_compare(vec![a.clone(), b.clone(), c.clone()], cx));
            assert_eq!(s.compare_items(), &[a.clone(), b.clone(), c.clone()]);
        });
        let op = state.update(cx, |s, cx| {
            s.begin_optimistic_delete(vec![a.clone()], DeleteVerb::Trash, cx)
        });
        state.read_with(cx, |s, _| {
            assert_eq!(s.compare_items(), &[b.clone(), c.clone()]);
        });
        state.update(cx, |s, cx| s.commit_optimistic_delete(op, &[], &[], cx));
        state.read_with(cx, |s, _| {
            assert_eq!(s.compare_items(), &[a, b, c]);
            assert_eq!(s.compare_total(), 3);
        });
    }
}

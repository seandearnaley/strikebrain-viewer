use std::fmt::Display;
use std::path::{Path, PathBuf};

use explorer::{Check, Kind};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::{DialogEntrance, DialogFooter};
use gpui_kit::component::input::{Copy, Cut, Input, InputEvent, InputState, Paste, Undo};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, WindowExt as _, v_flex};
use gpui_kit::{
    Anchor, App, AppContext as _, ClipboardEntry, Context, Entity, InteractiveElement, IntoElement,
    ParentElement as _, Render, SharedString, Styled as _, Subscription, TestSupportExt as _,
    WeakEntity, Window, div, prelude::*, px,
};

use crate::commands::dispatch::{
    CommandError, validate_undo_paths_in_workspace, validate_workspace_leaf_path,
    validate_workspace_path,
};
use crate::explorer_panel::{counted, grouped};
use crate::file_ops::{
    self, ConflictPolicy, FileClipboardOp, FileOpError, TrashBackend, UndoEntry, UndoFailure,
    UndoId, display_name, stem_selection_end, validate_entry_name,
};
use crate::keys::{MoveHere, MoveTo, MoveToTrash, NewFolder, RenameItem};
use crate::state::{AppState, DeleteVerb, FileOpRequest, StageView};

use super::{AppView, Pane};

pub(crate) mod leave;
#[cfg(test)]
mod tests;

struct FileOpToast;

pub(super) enum QueuedFileOp {
    CheckTransfer {
        sources: Vec<PathBuf>,
        dest_dir: PathBuf,
        is_move: bool,
        clear_clipboard: Option<u64>,
    },
    Transfer {
        sources: Vec<PathBuf>,
        dest_dir: PathBuf,
        is_move: bool,
        policy: ConflictPolicy,
        clear_clipboard: Option<u64>,
        enforce_workspace: bool,
    },
    Trash {
        op_id: u64,
        paths: Vec<PathBuf>,
        enforce_workspace: bool,
    },
    PermanentDelete {
        op_id: u64,
        paths: Vec<PathBuf>,
    },
    Rename {
        path: PathBuf,
        new_name: String,
        enforce_workspace: bool,
    },
    NewFolder {
        parent: PathBuf,
        name: Option<String>,
        inline_rename: bool,
        enforce_workspace: bool,
    },
    Undo {
        id: Option<UndoId>,
        enforce_workspace: bool,
    },
}

struct UndoOffer {
    id: UndoId,
    label: String,
}

type RenameSubmitFn = Box<dyn Fn(String, &mut Window, &mut App)>;

struct RenameDialogView {
    input: Entity<InputState>,
    error: Option<SharedString>,
    on_submit: RenameSubmitFn,
    _sub: Subscription,
}

impl RenameDialogView {
    fn new(
        initial_name: String,
        is_dir: bool,
        on_submit: impl Fn(String, &mut Window, &mut App) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let stem_end = stem_selection_end(&initial_name, is_dir);
        let input = cx.new(|cx| {
            let mut state = InputState::new(window, cx).default_value(initial_name);
            state.focus(window, cx);
            state.set_selections(vec![(0..stem_end, false)], cx);
            state
        });
        let sub =
            cx.subscribe_in(
                &input,
                window,
                |this, _, event: &InputEvent, window, cx| match event {
                    InputEvent::PressEnter { .. } => this.submit(window, cx),
                    InputEvent::Change => {
                        if this.error.take().is_some() {
                            cx.notify();
                        }
                    }
                    InputEvent::Focus | InputEvent::Blur => {}
                },
            );
        Self {
            input,
            error: None,
            on_submit: Box::new(on_submit),
            _sub: sub,
        }
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let value = self.input.read(cx).value().to_string();
        match validate_entry_name(&value) {
            Ok(valid) => {
                let name = valid.to_owned();
                window.close_dialog(cx);
                (self.on_submit)(name, window, cx);
            }
            Err(err) => {
                self.error = Some(err.to_string().into());
                cx.notify();
            }
        }
    }
}

impl Render for RenameDialogView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let error = self.error.clone();
        let danger = cx.theme().danger;
        v_flex()
            .id("rename-dialog-body")
            .test_support()
            .gap_2()
            .child(Input::new(&self.input).id("rename-input"))
            .when_some(error, |col, msg| {
                col.child(
                    div()
                        .id("rename-error")
                        .test_support()
                        .text_xs()
                        .text_color(danger)
                        .child(msg),
                )
            })
    }
}

impl AppView {
    pub(crate) fn enqueue_programmatic_trash(
        &mut self,
        paths: Vec<PathBuf>,
        enforce_workspace: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let paths = self.filter_mutable_paths(paths, false, cx);
        if paths.is_empty() {
            return;
        }
        let op_id = self.state.update(cx, |state, cx| {
            state.begin_optimistic_delete(paths.clone(), DeleteVerb::Trash, cx)
        });
        if enforce_workspace {
            let items = item_count_label(paths.len());
            push_agent_notice(format!("Agent is moving {items} to Trash"), window, cx);
        }
        self.enqueue_file_op(
            QueuedFileOp::Trash {
                op_id,
                paths,
                enforce_workspace,
            },
            window,
            cx,
        );
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "programmatic transfer threads sources, destination, mode, policy, workspace enforcement, window, and context"
    )]
    pub(crate) fn enqueue_programmatic_transfer(
        &mut self,
        sources: Vec<PathBuf>,
        dest_dir: PathBuf,
        is_move: bool,
        policy: ConflictPolicy,
        enforce_workspace: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if enforce_workspace {
            let verb = if is_move { "moving" } else { "copying" };
            let items = item_count_label(sources.len());
            push_agent_notice(format!("Agent is {verb} {items}"), window, cx);
        }
        self.enqueue_file_op(
            QueuedFileOp::Transfer {
                sources,
                dest_dir,
                is_move,
                policy,
                clear_clipboard: None,
                enforce_workspace,
            },
            window,
            cx,
        );
    }

    pub(crate) fn enqueue_programmatic_rename(
        &mut self,
        path: PathBuf,
        new_name: String,
        enforce_workspace: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let state = self.state.read(cx);
        if !path.is_absolute() || state.is_top_level_path(&path) || state.is_path_deleting(&path) {
            return;
        }
        self.enqueue_file_op(
            QueuedFileOp::Rename {
                path,
                new_name,
                enforce_workspace,
            },
            window,
            cx,
        );
    }

    pub(crate) fn enqueue_programmatic_new_folder(
        &mut self,
        parent: PathBuf,
        name: String,
        enforce_workspace: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.enqueue_file_op(
            QueuedFileOp::NewFolder {
                parent,
                name: Some(name),
                inline_rename: false,
                enforce_workspace,
            },
            window,
            cx,
        );
    }

    pub(crate) fn has_pending_file_ops(&self) -> bool {
        self.file_op_running || !self.pending_file_ops.is_empty()
    }

    pub(crate) fn enqueue_programmatic_undo(
        &mut self,
        id: Option<UndoId>,
        enforce_workspace: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.enqueue_file_op(
            QueuedFileOp::Undo {
                id,
                enforce_workspace,
            },
            window,
            cx,
        );
    }

    pub(super) fn bind_file_op_actions<E: InteractiveElement>(el: E, cx: &Context<Self>) -> E {
        el.on_action(cx.listener(Self::action_file_copy))
            .on_action(cx.listener(Self::action_file_cut))
            .on_action(cx.listener(Self::action_file_paste))
            .on_action(cx.listener(Self::action_move_here))
            .on_action(cx.listener(Self::action_move_to))
            .on_action(cx.listener(Self::action_move_to_trash))
            .on_action(cx.listener(Self::action_file_undo))
            .on_action(cx.listener(Self::action_rename_item))
            .on_action(cx.listener(Self::action_new_folder))
    }

    pub(super) fn handle_file_op_request(
        &mut self,
        request: &FileOpRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match request {
            FileOpRequest::Copy(paths) => self.copy_paths_to_clipboard(paths, cx),
            FileOpRequest::Cut(paths) => self.cut_paths_to_clipboard(paths, cx),
            FileOpRequest::Paste {
                dest_dir,
                force_move,
            } => self.paste_into(dest_dir.clone(), *force_move, window, cx),
            FileOpRequest::Transfer {
                sources,
                dest_dir,
                is_move,
            } => {
                self.start_transfer(
                    sources.clone(),
                    dest_dir.clone(),
                    *is_move,
                    None,
                    window,
                    cx,
                );
            }
            FileOpRequest::MoveTo(paths) => self.open_move_dialog(paths.clone(), window, cx),
            FileOpRequest::Trash(paths) => self.start_trash(paths.clone(), window, cx),
            FileOpRequest::Rename(path) => self.start_rename(path, window, cx),
            FileOpRequest::CommitRename { path, new_name } => {
                self.execute_rename(path.clone(), new_name.clone(), window, cx);
            }
            FileOpRequest::NewFolder(parent) => {
                self.create_new_folder(parent.clone(), window, cx);
            }
        }
    }

    fn action_file_copy(&mut self, _: &Copy, window: &mut Window, cx: &mut Context<Self>) {
        if Self::editing_text_or_dialog(window, cx) {
            return;
        }
        let targets = self.action_targets(true, window, cx);
        if !targets.is_empty() {
            self.copy_paths_to_clipboard(&targets, cx);
        }
    }

    fn action_file_cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        if Self::editing_text_or_dialog(window, cx) {
            return;
        }
        let targets = self.action_targets(false, window, cx);
        if !targets.is_empty() {
            self.cut_paths_to_clipboard(&targets, cx);
        }
    }

    fn action_file_paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if Self::editing_text_or_dialog(window, cx) {
            return;
        }
        if let Some(dest) = self.paste_destination(window, cx) {
            self.paste_into(dest, false, window, cx);
        }
    }

    fn action_move_here(&mut self, _: &MoveHere, window: &mut Window, cx: &mut Context<Self>) {
        if Self::editing_text_or_dialog(window, cx) {
            return;
        }
        if let Some(dest) = self.paste_destination(window, cx) {
            self.paste_into(dest, true, window, cx);
        }
    }

    fn action_move_to(&mut self, _: &MoveTo, window: &mut Window, cx: &mut Context<Self>) {
        if Self::editing_text_or_dialog(window, cx) {
            return;
        }
        let targets = self.action_targets(false, window, cx);
        if !targets.is_empty() {
            self.open_move_dialog(targets, window, cx);
        }
    }

    fn action_move_to_trash(
        &mut self,
        _: &MoveToTrash,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if Self::editing_text_or_dialog(window, cx) {
            return;
        }
        if self.focused_pane(window, cx) == Some(Pane::Tree) {
            let remove_root = {
                let state = self.state.read(cx);
                state
                    .focus()
                    .is_some_and(|focus| state.is_folder_row(focus))
            };
            if remove_root {
                self.state.update(cx, AppState::remove_focus_folder);
                return;
            }
        }
        let targets = self.action_targets(false, window, cx);
        if !targets.is_empty() {
            self.start_trash(targets, window, cx);
        }
    }

    fn action_file_undo(&mut self, _: &Undo, window: &mut Window, cx: &mut Context<Self>) {
        if Self::editing_text_or_dialog(window, cx) {
            return;
        }
        self.run_file_undo(None, window, cx);
    }

    fn action_rename_item(&mut self, _: &RenameItem, window: &mut Window, cx: &mut Context<Self>) {
        if Self::editing_text_or_dialog(window, cx) {
            return;
        }
        let Some(path) = self.single_non_root_target(window, cx) else {
            return;
        };
        self.start_rename(&path, window, cx);
    }

    fn start_rename(&self, path: &Path, window: &mut Window, cx: &mut Context<Self>) {
        if !path.is_absolute() || self.state.read(cx).is_top_level_path(path) {
            return;
        }
        if !self.explorer_hidden
            && self.explorer.update(cx, |panel, cx| {
                panel.begin_inline_rename(path.to_path_buf(), window, cx)
            })
        {
            return;
        }
        Self::open_rename_dialog(path, window, cx);
    }

    fn action_new_folder(&mut self, _: &NewFolder, window: &mut Window, cx: &mut Context<Self>) {
        if Self::editing_text_or_dialog(window, cx) {
            return;
        }
        let Some(parent) = self.paste_destination(window, cx) else {
            return;
        };
        self.create_new_folder(parent, window, cx);
    }

    pub(crate) fn editing_text_or_dialog(window: &mut Window, cx: &mut App) -> bool {
        window.has_active_dialog(cx)
            || window
                .focused_input(cx)
                .is_some_and(|input| input.as_editor().is_none())
    }

    fn action_targets(&self, allow_top_level: bool, window: &Window, cx: &App) -> Vec<PathBuf> {
        let state = self.state.read(cx);
        let pane = self.focused_pane(window, cx);
        let raw = match pane {
            Some(Pane::Tree) => Self::tree_targets(state, allow_top_level),
            Some(Pane::Stage) => self.stage_targets(state, allow_top_level, cx),
            Some(Pane::Filter) | None => Vec::new(),
        };
        raw.into_iter()
            .filter(|path| {
                path.is_absolute() && (allow_top_level || !state.is_top_level_path(path))
            })
            .collect()
    }

    fn tree_targets(state: &AppState, allow_top_level: bool) -> Vec<PathBuf> {
        let Some(explorer) = state.explorer() else {
            return Vec::new();
        };
        let tree = explorer.tree();
        let Some(focus) = state.focus() else {
            return Vec::new();
        };
        let Some(id) = tree.node(focus) else {
            return Vec::new();
        };
        if state.selected_count() > 0 && explorer.check(id) == Check::On {
            let selected = state.selected_paths();
            if !selected.is_empty() {
                return selected;
            }
        }
        if !allow_top_level && state.is_folder_row(focus) {
            return Vec::new();
        }
        vec![tree.abs_path(id)]
    }

    fn stage_targets(&self, state: &AppState, allow_top_level: bool, cx: &App) -> Vec<PathBuf> {
        let pane_stage = self.stage.read(cx);
        if state.shows_compare() {
            return pane_stage.active_compare_path(cx).into_iter().collect();
        }
        if state.shows_search() {
            return pane_stage
                .search()
                .read(cx)
                .selected_path()
                .into_iter()
                .collect();
        }
        if let Some(path) = pane_stage
            .storage_pointed(cx)
            .or_else(|| pane_stage.atlas_pointed(cx))
        {
            return vec![path];
        }
        if state.stage_view() == StageView::Folder
            && let Some(node) = pane_stage.gallery_pointed(cx)
            && let Some(explorer) = state.explorer()
            && let Some(id) = explorer.tree().node(node)
        {
            if state.selected_count() > 0 && explorer.check(id) == Check::On {
                let selected = state.selected_paths();
                if !selected.is_empty() {
                    return selected;
                }
            }
            return vec![explorer.tree().abs_path(id)];
        }
        if state.shows_gallery()
            && let Some(node) = pane_stage.gallery_pointed(cx)
            && let Some(explorer) = state.explorer()
            && let Some(id) = explorer.tree().node(node)
        {
            return vec![explorer.tree().abs_path(id)];
        }
        let Some(path) = state.pointed(true) else {
            return Vec::new();
        };
        if !allow_top_level && state.is_top_level_path(&path) {
            return Vec::new();
        }
        vec![path]
    }

    fn single_non_root_target(&self, window: &Window, cx: &App) -> Option<PathBuf> {
        let state = self.state.read(cx);
        let path = match self.focused_pane(window, cx) {
            Some(Pane::Stage) => {
                let pane_stage = self.stage.read(cx);
                if state.shows_compare() {
                    pane_stage.active_compare_path(cx)
                } else if state.shows_search() {
                    pane_stage.search().read(cx).selected_path()
                } else if let Some(path) = pane_stage
                    .storage_pointed(cx)
                    .or_else(|| pane_stage.atlas_pointed(cx))
                {
                    Some(path)
                } else if let Some(node) = pane_stage.gallery_pointed(cx) {
                    let tree = state.explorer()?.tree();
                    Some(tree.abs_path(tree.node(node)?))
                } else {
                    state.pointed(true)
                }
            }
            Some(Pane::Tree) => {
                let focus = state.focus()?;
                if state.is_folder_row(focus) {
                    return None;
                }
                let tree = state.explorer()?.tree();
                Some(tree.abs_path(tree.node(focus)?))
            }
            Some(Pane::Filter) | None => None,
        }?;
        (path.is_absolute() && !state.is_top_level_path(&path)).then_some(path)
    }

    fn paste_destination(&self, window: &Window, cx: &App) -> Option<PathBuf> {
        let state = self.state.read(cx);
        let candidate = match self.focused_pane(window, cx) {
            Some(Pane::Stage) => {
                let pane_stage = self.stage.read(cx);
                if state.shows_compare() {
                    let path = pane_stage.active_compare_path(cx)?;
                    directory_of(&path)
                } else if state.shows_search() {
                    let path = pane_stage.search().read(cx).selected_path()?;
                    directory_of(&path)
                } else if let Some(dir) = pane_stage.storage_current_dir(cx) {
                    Some(dir)
                } else if state.stage_view() == StageView::Folder {
                    let (explorer, id) = state.current_node()?;
                    Some(explorer.tree().abs_path(id))
                } else if state.shows_gallery() {
                    let node = pane_stage.gallery_pointed(cx)?;
                    let tree = state.explorer()?.tree();
                    let path = tree.abs_path(tree.node(node)?);
                    path.parent().map(Path::to_path_buf)
                } else {
                    let path = state.pointed(true)?;
                    directory_of(&path)
                }
            }
            Some(Pane::Tree) => {
                let explorer = state.explorer()?;
                let tree = explorer.tree();
                let id = tree.node(state.focus()?)?;
                let path = tree.abs_path(id);
                if tree.kind(id) == Kind::Dir {
                    Some(path)
                } else {
                    path.parent().map(Path::to_path_buf)
                }
            }
            Some(Pane::Filter) | None => None,
        }?;
        (candidate.is_absolute() && candidate.is_dir()).then_some(candidate)
    }

    fn copy_paths_to_clipboard(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| {
            let _set = state.set_file_clipboard(FileClipboardOp::Copy, paths, cx);
        });
    }

    fn cut_paths_to_clipboard(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        let non_roots: Vec<PathBuf> = {
            let state = self.state.read(cx);
            paths
                .iter()
                .filter(|path| path.is_absolute() && !state.is_top_level_path(path))
                .cloned()
                .collect()
        };
        if non_roots.is_empty() {
            return;
        }
        self.state.update(cx, |state, cx| {
            let _set = state.set_file_clipboard(FileClipboardOp::Cut, &non_roots, cx);
        });
    }

    fn resolve_clipboard_sources(&self, cx: &App) -> Option<(Vec<PathBuf>, bool, Option<u64>)> {
        let external = external_clipboard_paths(cx);
        let in_app = self.state.read(cx).file_clipboard().cloned();
        if let Some(clip) = &in_app {
            if let Some(ext) = external {
                let changed_externally = clip.os_snapshot() != Some(ext.as_slice());
                if changed_externally {
                    return Some((ext, false, None));
                }
            }
            return Some((
                clip.paths.clone(),
                clip.op == FileClipboardOp::Cut,
                Some(clip.generation()),
            ));
        }
        external.map(|ext| (ext, false, None))
    }

    fn paste_into(
        &mut self,
        dest_dir: PathBuf,
        force_move: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((sources, was_cut, clipboard_gen)) = self.resolve_clipboard_sources(cx) else {
            return;
        };
        let is_move = force_move || was_cut;
        let sources = self.filter_mutable_paths(sources, !is_move, cx);
        if sources.is_empty() {
            return;
        }
        let clear_after = if is_move { clipboard_gen } else { None };
        self.start_transfer(sources, dest_dir, is_move, clear_after, window, cx);
    }

    fn filter_mutable_paths(
        &self,
        paths: Vec<PathBuf>,
        allow_top_level: bool,
        cx: &App,
    ) -> Vec<PathBuf> {
        let state = self.state.read(cx);
        paths
            .into_iter()
            .filter(|path| {
                path.is_absolute()
                    && !state.is_path_deleting(path)
                    && (allow_top_level || !state.is_top_level_path(path))
            })
            .collect()
    }

    pub(super) fn start_transfer(
        &mut self,
        sources: Vec<PathBuf>,
        dest_dir: PathBuf,
        is_move: bool,
        clear_clipboard: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let sources = self.filter_mutable_paths(sources, !is_move, cx);
        if sources.is_empty() {
            return;
        }
        self.enqueue_file_op(
            QueuedFileOp::CheckTransfer {
                sources,
                dest_dir,
                is_move,
                clear_clipboard,
            },
            window,
            cx,
        );
    }

    fn run_transfer_check_now(
        sources: Vec<PathBuf>,
        dest_dir: PathBuf,
        is_move: bool,
        clear_clipboard: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.spawn_in(window, async move |this, cx| {
            let (sources, dest_dir, conflicts) = cx
                .background_spawn(async move {
                    let conflicts = file_ops::detect_conflicts(&sources, &dest_dir, is_move);
                    (sources, dest_dir, conflicts)
                })
                .await;
            let _alive = this.update_in(cx, |this, window, cx| {
                if conflicts.is_empty() {
                    this.pending_file_ops.push_front(QueuedFileOp::Transfer {
                        sources,
                        dest_dir,
                        is_move,
                        policy: ConflictPolicy::Fail,
                        clear_clipboard,
                        enforce_workspace: false,
                    });
                } else {
                    this.stay(window, cx);
                    Self::open_conflict_dialog(
                        sources,
                        dest_dir,
                        &conflicts,
                        is_move,
                        clear_clipboard,
                        window,
                        cx,
                    );
                }
                this.finish_file_op(window, cx);
            });
        })
        .detach();
    }

    fn open_conflict_dialog(
        sources: Vec<PathBuf>,
        dest_dir: PathBuf,
        conflicts: &[PathBuf],
        is_move: bool,
        clear_clipboard: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let dest_name = display_name(&dest_dir);
        let body: SharedString = if conflicts.len() == 1 {
            format!(
                "'{}' already exists in '{dest_name}'.",
                display_name(&conflicts[0])
            )
            .into()
        } else {
            format!(
                "{} items already exist in '{dest_name}'.",
                grouped(conflicts.len())
            )
            .into()
        };
        let multi = sources.len() > 1;
        let view = cx.weak_entity();
        window.open_dialog(cx, move |dialog, _, _| {
            let mut footer = DialogFooter::new().child(
                Button::new("conflict-cancel")
                    .small()
                    .label("Cancel")
                    .on_click(|_, window, cx| window.close_dialog(cx)),
            );
            if multi {
                footer = footer.child(
                    conflict_action_button(
                        "conflict-skip",
                        "Skip",
                        ConflictPolicy::Skip,
                        &view,
                        &sources,
                        &dest_dir,
                        is_move,
                        clear_clipboard,
                    )
                    .outline(),
                );
            }
            footer = footer
                .child(
                    conflict_action_button(
                        "conflict-keep-both",
                        "Keep Both",
                        ConflictPolicy::KeepBoth,
                        &view,
                        &sources,
                        &dest_dir,
                        is_move,
                        clear_clipboard,
                    )
                    .outline(),
                )
                .child(
                    conflict_action_button(
                        "conflict-replace",
                        "Replace",
                        ConflictPolicy::Replace,
                        &view,
                        &sources,
                        &dest_dir,
                        is_move,
                        clear_clipboard,
                    )
                    .danger(),
                );
            dialog
                .title("Name Conflict")
                .width(px(420.))
                .centered()
                .entrance(DialogEntrance::None)
                .child(
                    div()
                        .id("conflict-description")
                        .test_support()
                        .text_sm()
                        .child(body.clone()),
                )
                .footer(footer)
        });
    }

    fn enqueue_file_op(&mut self, op: QueuedFileOp, window: &mut Window, cx: &mut Context<Self>) {
        self.pending_file_ops.push_back(op);
        self.drain_file_op_queue(window, cx);
    }

    fn finish_file_op(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.file_op_running = false;
        self.drain_file_op_queue(window, cx);
        self.leave_if_idle(window, cx);
    }

    fn recheck_items(
        &self,
        paths: &[PathBuf],
        are_copied: bool,
        cx: &App,
    ) -> Result<Vec<PathBuf>, String> {
        let state = self.state.read(cx);
        let roots = state.open_folder_roots();
        let mut valid = Vec::with_capacity(paths.len());
        for path in paths {
            let item = validate_workspace_leaf_path(path, &roots).map_err(|e| why(path, &e))?;
            if !are_copied && state.is_top_level_path(&item) {
                return Err(format!("'{}' is a top-level folder", display_name(&item)));
            }
            valid.push(item);
        }
        if valid.is_empty() {
            return Err("no item was given".to_owned());
        }
        Ok(valid)
    }

    fn recheck_folder(&self, folder: &Path, cx: &App) -> Result<PathBuf, String> {
        let roots = self.state.read(cx).open_folder_roots();
        let valid =
            validate_workspace_path(folder, &roots, false).map_err(|err| why(folder, &err))?;
        if valid.is_dir() {
            Ok(valid)
        } else {
            Err(format!("'{}' is not a folder", display_name(&valid)))
        }
    }

    fn recheck_transfer(
        &self,
        sources: &[PathBuf],
        dest_dir: &Path,
        is_move: bool,
        cx: &App,
    ) -> Result<(Vec<PathBuf>, PathBuf), String> {
        let dest = self.recheck_folder(dest_dir, cx)?;
        let sources = self.recheck_items(sources, !is_move, cx)?;
        let nested = sources
            .iter()
            .find(|src| file_ops::is_same_or_descendant(src, &dest));
        match nested {
            Some(src) => Err(FileOpError::SelfNesting(src.clone()).to_string()),
            None => Ok((sources, dest)),
        }
    }

    fn recheck_rename(&self, path: PathBuf, new_name: &str, cx: &App) -> Result<PathBuf, String> {
        let valid = self.recheck_items(&[path], false, cx)?.swap_remove(0);
        validate_entry_name(new_name).map_err(|err| err.to_string())?;
        Ok(valid)
    }

    fn recheck_new_folder(
        &self,
        parent: &Path,
        name: Option<&str>,
        cx: &App,
    ) -> Result<PathBuf, String> {
        let valid = self.recheck_folder(parent, cx)?;
        if let Some(raw) = name {
            validate_entry_name(raw).map_err(|err| err.to_string())?;
        }
        Ok(valid)
    }

    fn recheck_undo(&self, id: Option<UndoId>, cx: &App) -> Result<(), String> {
        let state = self.state.read(cx);
        let roots = state.open_folder_roots();
        let entry = state
            .peek_undo_entry(id)
            .ok_or_else(|| "there is nothing to undo".to_owned())?;
        validate_undo_paths_in_workspace(&entry.workspace_paths(), &roots)
            .map_err(|err| err.to_string())
    }

    fn accept_agent_op<T>(
        &mut self,
        checked: Result<T, String>,
        command: &str,
        action: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<T> {
        let reason = match checked {
            Ok(accepted) => return Some(accepted),
            Err(reason) => reason,
        };
        let message = format!("Agent couldn't {action}: {reason}. Nothing changed");
        self.record_mcp_audit("execute_command", command, false, message.clone(), cx);
        self.report_failure(&message, window, cx);
        None
    }

    #[expect(
        clippy::too_many_lines,
        reason = "dispatches each serialized file operation with dequeue-time MCP containment revalidation"
    )]
    fn drain_file_op_queue(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.file_op_running {
            return;
        }
        while let Some(next) = self.pending_file_ops.pop_front() {
            match next {
                QueuedFileOp::CheckTransfer {
                    sources,
                    dest_dir,
                    is_move,
                    clear_clipboard,
                } => {
                    self.file_op_running = true;
                    Self::run_transfer_check_now(
                        sources,
                        dest_dir,
                        is_move,
                        clear_clipboard,
                        window,
                        cx,
                    );
                    return;
                }
                QueuedFileOp::Transfer {
                    sources,
                    dest_dir,
                    is_move,
                    policy,
                    clear_clipboard,
                    enforce_workspace,
                } => {
                    let (sources, dest_dir) = if enforce_workspace {
                        let checked = self.recheck_transfer(&sources, &dest_dir, is_move, cx);
                        let (command, verb) = if is_move {
                            ("file.move_paths", "move")
                        } else {
                            ("file.copy_paths", "copy")
                        };
                        let action = format!("{verb} {}", item_count_label(sources.len()));
                        let Some(pair) =
                            self.accept_agent_op(checked, command, &action, window, cx)
                        else {
                            continue;
                        };
                        pair
                    } else {
                        (sources, dest_dir)
                    };
                    self.file_op_running = true;
                    self.run_transfer_now(
                        sources,
                        dest_dir,
                        is_move,
                        policy,
                        clear_clipboard,
                        window,
                        cx,
                    );
                    return;
                }
                QueuedFileOp::Trash {
                    op_id,
                    paths,
                    enforce_workspace,
                } => {
                    let paths = if enforce_workspace {
                        let checked = self.recheck_items(&paths, false, cx);
                        let action = format!("move {} to Trash", item_count_label(paths.len()));
                        let command = "file.move_to_trash";
                        let Some(valid) =
                            self.accept_agent_op(checked, command, &action, window, cx)
                        else {
                            self.commit_delete_and_refresh(op_id, &[], &paths, cx);
                            continue;
                        };
                        valid
                    } else {
                        paths
                    };
                    self.file_op_running = true;
                    self.run_trash_now(op_id, paths, window, cx);
                    return;
                }
                QueuedFileOp::PermanentDelete { op_id, paths } => {
                    self.file_op_running = true;
                    self.run_permanent_delete_now(op_id, paths, window, cx);
                    return;
                }
                QueuedFileOp::Rename {
                    path,
                    new_name,
                    enforce_workspace,
                } => {
                    let path = if enforce_workspace {
                        let action = format!("rename '{}'", display_name(&path));
                        let checked = self.recheck_rename(path, &new_name, cx);
                        let command = "file.rename_path";
                        let Some(valid) =
                            self.accept_agent_op(checked, command, &action, window, cx)
                        else {
                            continue;
                        };
                        valid
                    } else {
                        path
                    };
                    self.file_op_running = true;
                    self.run_rename_now(path, new_name, window, cx);
                    return;
                }
                QueuedFileOp::NewFolder {
                    parent,
                    name,
                    inline_rename,
                    enforce_workspace,
                } => {
                    let parent = if enforce_workspace {
                        let checked = self.recheck_new_folder(&parent, name.as_deref(), cx);
                        let action = format!("create a folder in '{}'", display_name(&parent));
                        let command = "file.create_folder";
                        let Some(valid) =
                            self.accept_agent_op(checked, command, &action, window, cx)
                        else {
                            continue;
                        };
                        valid
                    } else {
                        parent
                    };
                    self.file_op_running = true;
                    Self::run_new_folder_now(parent, name, inline_rename, window, cx);
                    return;
                }
                QueuedFileOp::Undo {
                    id,
                    enforce_workspace,
                } => {
                    if enforce_workspace {
                        let checked = self.recheck_undo(id, cx);
                        if self
                            .accept_agent_op(checked, "file.undo", "undo", window, cx)
                            .is_none()
                        {
                            continue;
                        }
                    }
                    if self.run_undo_now(id, window, cx) {
                        self.file_op_running = true;
                        return;
                    }
                }
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "transfer execution carries source list, destination, mode, policy, and clipboard cleanup flag"
    )]
    fn run_transfer_now(
        &mut self,
        sources: Vec<PathBuf>,
        dest_dir: PathBuf,
        is_move: bool,
        policy: ConflictPolicy,
        clear_clipboard: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut to_release = Vec::new();
        if is_move {
            to_release.extend(sources.iter().cloned());
        }
        if policy == ConflictPolicy::Replace {
            for src in &sources {
                if let Some(name) = src.file_name() {
                    to_release.push(dest_dir.join(name));
                }
            }
        }
        let released_video = if to_release.is_empty() {
            None
        } else {
            self.stage
                .update(cx, |stage, cx| stage.release_handles_for(&to_release, cx))
        };
        let backend: TrashBackend = self.state.read(cx).trash_backend().clone();
        let dest_for_msg = dest_dir.clone();
        let asked: Vec<PathBuf> = sources.iter().chain([&dest_dir]).cloned().collect();
        cx.spawn_in(window, async move |this, cx| {
            let outcome = cx
                .background_spawn(async move {
                    if let Some(stream) = released_video {
                        stream.close_and_join();
                    }
                    if is_move {
                        match file_ops::move_entries(&sources, &dest_dir, policy, &backend) {
                            Ok(res) => Ok(unpack_move_outcome(res, &dest_dir)),
                            Err(err) => {
                                let mut left = sources;
                                left.retain(|path| file_ops::path_exists_no_follow(path));
                                let partial = unpack_move_outcome(err.partial, &dest_dir);
                                Err((err.error, partial, left))
                            }
                        }
                    } else {
                        match file_ops::copy_entries(&sources, &dest_dir, policy, &backend) {
                            Ok(res) => Ok(unpack_copy_outcome(res, &dest_dir)),
                            Err(err) => {
                                let partial = unpack_copy_outcome(err.partial, &dest_dir);
                                Err((err.error, partial, sources))
                            }
                        }
                    }
                })
                .await;
            let _alive = this.update_in(cx, |this, window, cx| {
                match outcome {
                    Ok((affected, focus, undo, count)) => {
                        if let Some(generation) = clear_clipboard {
                            this.state.update(cx, |state, cx| {
                                state.keep_in_file_clipboard(&[], generation, cx);
                            });
                        }
                        let offer = this.remember_undo(undo, cx);
                        if count == 0 {
                            this.after_disk_change(&asked, None, cx);
                        } else {
                            if is_move {
                                this.state.update(cx, |s, _| {
                                    s.record_move_destination(dest_for_msg.clone());
                                });
                            }
                            this.after_disk_change(&affected, focus, cx);
                            let verb = if is_move { "Moved" } else { "Copied" };
                            let message = format!(
                                "{verb} {} to '{}'",
                                item_count_label(count),
                                display_name(&dest_for_msg)
                            );
                            Self::push_undo_toast(message, offer, window, cx);
                        }
                    }
                    Err((err, (affected, focus, undo, _), left)) => {
                        if let Some(generation) = clear_clipboard {
                            this.state.update(cx, |state, cx| {
                                state.keep_in_file_clipboard(&left, generation, cx);
                            });
                        }
                        let _offer = this.remember_undo(undo, cx);
                        let touched: Vec<PathBuf> = affected.into_iter().chain(asked).collect();
                        this.after_disk_change(&touched, focus, cx);
                        this.report_failure(&err, window, cx);
                    }
                }
                this.finish_file_op(window, cx);
            });
        })
        .detach();
    }

    fn start_trash(&mut self, paths: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        self.enqueue_programmatic_trash(paths, false, window, cx);
    }

    fn run_trash_now(
        &mut self,
        op_id: u64,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let released_video = self
            .stage
            .update(cx, |stage, cx| stage.release_handles_for(&paths, cx));
        let backend: TrashBackend = self.state.read(cx).trash_backend().clone();
        let asked = paths.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    if let Some(stream) = released_video {
                        stream.close_and_join();
                    }
                    file_ops::trash_entries(&paths, &backend)
                })
                .await;
            let _alive = this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(outcome) => {
                        let count = outcome.entries.len();
                        let affected: Vec<PathBuf> =
                            outcome.entries.iter().map(|e| e.original.clone()).collect();
                        let single_name =
                            (count == 1).then(|| display_name(&outcome.entries[0].original));
                        let offer = this.remember_undo(outcome.undo, cx);
                        this.commit_delete_and_refresh(op_id, &affected, &asked, cx);
                        if count > 0 {
                            let message = match single_name {
                                Some(name) => format!("Moved '{name}' to Trash"),
                                None => format!("Moved {} to Trash", item_count_label(count)),
                            };
                            Self::push_undo_toast(message, offer, window, cx);
                        }
                    }
                    Err(err) => {
                        let partial_affected: Vec<PathBuf> = err
                            .partial
                            .entries
                            .iter()
                            .map(|e| e.original.clone())
                            .collect();
                        let _offer = this.remember_undo(err.partial.undo, cx);
                        this.commit_delete_and_refresh(op_id, &partial_affected, &asked, cx);
                        this.report_or_offer_permanent_delete(err.error, window, cx);
                    }
                }
                this.finish_file_op(window, cx);
            });
        })
        .detach();
    }

    fn report_failure(
        &mut self,
        error: &impl Display,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.stay(window, cx);
        push_error_toast(error, window, cx);
    }

    fn report_or_offer_permanent_delete(
        &mut self,
        error: FileOpError,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match error {
            FileOpError::TrashUnavailable { paths, .. } => {
                self.stay(window, cx);
                Self::open_permanent_delete_dialog(paths, window, cx);
            }
            other => self.report_failure(&other, window, cx),
        }
    }

    fn open_permanent_delete_dialog(
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let count = paths.len();
        let description: SharedString = if count == 1 {
            format!(
                "Trash is unavailable for '{}'. Deleting it permanently cannot be undone.",
                display_name(&paths[0])
            )
            .into()
        } else {
            format!(
                "Trash is unavailable for {}. Deleting them permanently cannot be undone.",
                item_count_label(count)
            )
            .into()
        };
        let view = cx.weak_entity();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let view = view.clone();
            let paths = paths.clone();
            alert
                .centered()
                .entrance(DialogEntrance::None)
                .title("Delete Permanently?")
                .description(description.clone())
                .on_ok(|_, _, _| true)
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("cancel")
                                .label("Cancel")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("delete-permanently")
                                .label("Delete Permanently")
                                .danger()
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    let _alive = view.update(cx, |this, cx| {
                                        this.execute_permanent_delete(paths.clone(), window, cx);
                                    });
                                }),
                        ),
                )
        });
    }

    fn execute_permanent_delete(
        &mut self,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let paths = self.filter_mutable_paths(paths, false, cx);
        if paths.is_empty() {
            return;
        }
        let op_id = self.state.update(cx, |state, cx| {
            state.begin_optimistic_delete(paths.clone(), DeleteVerb::Permanent, cx)
        });
        self.enqueue_file_op(QueuedFileOp::PermanentDelete { op_id, paths }, window, cx);
    }

    fn run_permanent_delete_now(
        &mut self,
        op_id: u64,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let released_video = self
            .stage
            .update(cx, |stage, cx| stage.release_handles_for(&paths, cx));
        let asked = paths.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    if let Some(stream) = released_video {
                        stream.close_and_join();
                    }
                    file_ops::delete_permanently(&paths)
                })
                .await;
            let _alive = this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(deleted) => {
                        this.commit_delete_and_refresh(op_id, &deleted, &asked, cx);
                        if !deleted.is_empty() {
                            let msg = if deleted.len() == 1 {
                                format!("Deleted '{}'", display_name(&deleted[0]))
                            } else {
                                format!("Deleted {}", item_count_label(deleted.len()))
                            };
                            Self::push_undo_toast(msg, None, window, cx);
                        }
                    }
                    Err(err) => {
                        this.commit_delete_and_refresh(op_id, &err.partial, &asked, cx);
                        this.report_failure(&err.error, window, cx);
                    }
                }
                this.finish_file_op(window, cx);
            });
        })
        .detach();
    }

    fn open_rename_dialog(path: &Path, window: &mut Window, cx: &mut Context<Self>) {
        if window.has_active_dialog(cx) {
            return;
        }
        let initial_name = display_name(path);
        let is_dir = std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_dir());
        let view = cx.weak_entity();
        let target = path.to_path_buf();
        let body = cx.new(|cx| {
            RenameDialogView::new(
                initial_name,
                is_dir,
                move |new_name, window, cx| {
                    let _alive = view.update(cx, |this, cx| {
                        this.execute_rename(target.clone(), new_name, window, cx);
                    });
                },
                window,
                cx,
            )
        });
        let submit_body = body.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            let submit_body = submit_body.clone();
            dialog
                .title("Rename")
                .width(px(360.))
                .centered()
                .entrance(DialogEntrance::None)
                .child(body.clone())
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("rename-cancel")
                                .small()
                                .label("Cancel")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("rename-confirm")
                                .small()
                                .primary()
                                .label("Rename")
                                .on_click(move |_, window, cx| {
                                    submit_body.update(cx, |body, cx| body.submit(window, cx));
                                }),
                        ),
                )
        });
    }

    pub(super) fn execute_rename(
        &mut self,
        path: PathBuf,
        new_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.enqueue_programmatic_rename(path, new_name, false, window, cx);
    }

    fn run_rename_now(
        &mut self,
        path: PathBuf,
        new_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let released_video = self.stage.update(cx, |stage, cx| {
            stage.release_handles_for(std::slice::from_ref(&path), cx)
        });
        let asked = path.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    if let Some(stream) = released_video {
                        stream.close_and_join();
                    }
                    file_ops::rename_entry(&path, &new_name)
                })
                .await;
            let _alive = this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(outcome) if outcome.from != outcome.to => {
                        let renamed_to = display_name(&outcome.to);
                        this.state.update(cx, |state, _| {
                            state.rename_compare_items(&outcome.from, &outcome.to);
                        });
                        let affected = vec![outcome.from, outcome.to.clone()];
                        let offer = this.remember_undo(Some(outcome.undo), cx);
                        this.after_disk_change(&affected, Some(outcome.to), cx);
                        Self::push_undo_toast(
                            format!("Renamed to '{renamed_to}'"),
                            offer,
                            window,
                            cx,
                        );
                    }
                    Ok(_) => this.after_disk_change(&[asked], None, cx),
                    Err(err) => {
                        this.after_disk_change(&[asked], None, cx);
                        this.report_failure(&err, window, cx);
                    }
                }
                this.finish_file_op(window, cx);
            });
        })
        .detach();
    }

    fn create_new_folder(&mut self, parent: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.enqueue_file_op(
            QueuedFileOp::NewFolder {
                parent,
                name: None,
                inline_rename: true,
                enforce_workspace: false,
            },
            window,
            cx,
        );
    }

    fn run_new_folder_now(
        parent: PathBuf,
        name: Option<String>,
        inline_rename: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let folder_name = name.unwrap_or_else(|| {
                        file_ops::unique_new_folder_name(&parent, "Untitled Folder")
                    });
                    file_ops::create_folder(&parent, &folder_name)
                })
                .await;
            let _alive = this.update_in(cx, |this, window, cx| {
                match result {
                    Ok((created, undo)) => {
                        let name = display_name(&created);
                        let affected = vec![created.clone()];
                        let offer = this.remember_undo(Some(undo), cx);
                        if inline_rename && !this.explorer_hidden {
                            this.state.update(cx, |state, _| {
                                state.set_pending_inline_rename(created.clone());
                            });
                        }
                        this.after_disk_change(&affected, Some(created), cx);
                        Self::push_undo_toast(format!("Created '{name}'"), offer, window, cx);
                    }
                    Err(err) => this.report_failure(&err, window, cx),
                }
                this.finish_file_op(window, cx);
            });
        })
        .detach();
    }

    fn remember_undo(
        &mut self,
        entry: Option<UndoEntry>,
        cx: &mut Context<Self>,
    ) -> Option<UndoOffer> {
        let entry = entry?;
        let label = entry.label();
        let id = self
            .state
            .update(cx, |state, cx| state.push_undo_entry(entry, cx));
        Some(UndoOffer { id, label })
    }

    fn run_file_undo(&mut self, id: Option<UndoId>, window: &mut Window, cx: &mut Context<Self>) {
        self.enqueue_programmatic_undo(id, false, window, cx);
    }

    fn run_undo_now(
        &mut self,
        id: Option<UndoId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let taken = self
            .state
            .update(cx, |state, cx| state.take_undo_entry(id, cx));
        let Some((id, entry)) = taken else {
            return false;
        };
        let release = undo_paths_to_release(&entry);
        let renamed = match &entry {
            UndoEntry::Renamed { from, to } => Some((to.clone(), from.clone())),
            _ => None,
        };
        let released_video = if release.is_empty() {
            None
        } else {
            self.stage
                .update(cx, |stage, cx| stage.release_handles_for(&release, cx))
        };
        let backend = self.state.read(cx).trash_backend().clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    if let Some(stream) = released_video {
                        stream.close_and_join();
                    }
                    file_ops::undo_entry(entry, &backend)
                })
                .await;
            let _alive = this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(outcome) => {
                        this.state.update(cx, |state, cx| {
                            state.clear_optimistic_deleted_paths(&outcome.affected_paths, cx);
                            if let Some((from, to)) = &renamed {
                                state.rename_compare_items(from, to);
                            }
                        });
                        this.stage.update(cx, |stage, cx| {
                            stage.clear_storage_deleted(&outcome.affected_paths, cx);
                        });
                        this.after_disk_change(&outcome.affected_paths, outcome.focus_path, cx);
                        Self::push_undo_toast(outcome.summary, None, window, cx);
                    }
                    Err(failure) => {
                        let UndoFailure {
                            error,
                            affected_paths: mut touched,
                            focus_path,
                            remaining,
                        } = *failure;
                        this.state.update(cx, |state, cx| {
                            if let Some(remaining) = remaining {
                                state.put_back_undo_entry(id, remaining, cx);
                            }
                            state.clear_optimistic_deleted_paths(&touched, cx);
                        });
                        this.stage.update(cx, |stage, cx| {
                            stage.clear_storage_deleted(&touched, cx);
                        });
                        touched.extend(release);
                        this.after_disk_change(&touched, focus_path, cx);
                        this.report_or_offer_permanent_delete(error, window, cx);
                    }
                }
                this.finish_file_op(window, cx);
            });
        })
        .detach();
        true
    }

    fn after_disk_change(
        &mut self,
        affected: &[PathBuf],
        focus_path: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let (_, rev) = self.state.update(cx, |state, cx| {
            state.refresh_affected_paths(affected, focus_path, cx)
        });
        self.stage.update(cx, |stage, cx| {
            stage.refresh_storage_for(affected, rev, &[], cx);
        });
    }

    fn commit_delete_and_refresh(
        &mut self,
        op_id: u64,
        succeeded: &[PathBuf],
        asked: &[PathBuf],
        cx: &mut Context<Self>,
    ) {
        let rev = self.state.update(cx, |state, cx| {
            let (started, rev) = state.refresh_affected_paths(asked, None, cx);
            state.commit_optimistic_delete(op_id, succeeded, &started, cx);
            rev
        });
        self.stage.update(cx, |stage, cx| {
            stage.refresh_storage_for(asked, rev, succeeded, cx);
        });
    }

    fn push_undo_toast(
        message: String,
        offer: Option<UndoOffer>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut note = Notification::new()
            .id::<FileOpToast>()
            .placement(Anchor::BottomRight)
            .ml_auto()
            .w(px(280.))
            .py_2()
            .px_3()
            .message(message);
        if let Some(UndoOffer { id, label }) = offer {
            let view: WeakEntity<Self> = cx.weak_entity();
            note = note
                .action(move |_, _, cx| {
                    let view = view.clone();
                    Button::new("file-op-undo")
                        .outline()
                        .label("Undo")
                        .tooltip(label.clone())
                        .on_click(cx.listener(move |toast, _, window, cx| {
                            toast.dismiss(window, cx);
                            let _alive = view.update(cx, |this, cx| {
                                this.run_file_undo(Some(id), window, cx);
                            });
                        }))
                })
                .autohide(true);
        }
        window.push_notification(note, cx);
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "conflict button captures id, label, policy, view handle, and transfer parameters"
)]
fn conflict_action_button(
    id: &'static str,
    label: &'static str,
    policy: ConflictPolicy,
    view: &WeakEntity<AppView>,
    sources: &[PathBuf],
    dest_dir: &Path,
    is_move: bool,
    clear_clipboard: Option<u64>,
) -> Button {
    let view = view.clone();
    let sources = sources.to_vec();
    let dest_dir = dest_dir.to_path_buf();
    Button::new(id)
        .small()
        .label(label)
        .on_click(move |_, window, cx| {
            window.close_dialog(cx);
            let _alive = view.update(cx, |this, cx| {
                this.enqueue_file_op(
                    QueuedFileOp::Transfer {
                        sources: sources.clone(),
                        dest_dir: dest_dir.clone(),
                        is_move,
                        policy,
                        clear_clipboard,
                        enforce_workspace: false,
                    },
                    window,
                    cx,
                );
            });
        })
}

fn push_agent_notice(message: String, window: &mut Window, cx: &mut App) {
    let note = Notification::new()
        .id::<FileOpToast>()
        .placement(Anchor::BottomRight)
        .ml_auto()
        .w(px(300.))
        .py_2()
        .px_3()
        .message(message);
    window.push_notification(note, cx);
}

pub(super) fn push_error_toast(err: &impl Display, window: &mut Window, cx: &mut App) {
    window.push_notification(
        Notification::warning(err.to_string())
            .id::<FileOpToast>()
            .placement(Anchor::BottomRight)
            .ml_auto()
            .w(px(280.))
            .py_2()
            .px_3(),
        cx,
    );
}

fn external_clipboard_paths(cx: &App) -> Option<Vec<PathBuf>> {
    let item = cx.read_from_clipboard()?;
    let paths: Vec<PathBuf> = item
        .entries()
        .iter()
        .filter_map(|entry| match entry {
            ClipboardEntry::ExternalPaths(ext) => Some(ext.paths().iter().cloned()),
            _ => None,
        })
        .flatten()
        .filter(|path| path.is_absolute())
        .collect();
    (!paths.is_empty()).then_some(paths)
}

fn directory_of(path: &Path) -> Option<PathBuf> {
    if path.is_dir() {
        Some(path.to_path_buf())
    } else {
        path.parent().map(Path::to_path_buf)
    }
}

fn why(path: &Path, refused: &CommandError) -> String {
    match refused {
        CommandError::Unavailable(_) => FileOpError::NotFound(path.to_path_buf()).to_string(),
        other => other.to_string(),
    }
}

fn item_count_label(count: usize) -> String {
    counted(count as u64, "item")
}

fn unpack_move_outcome(
    res: file_ops::MoveOutcome,
    dest_dir: &Path,
) -> (Vec<PathBuf>, Option<PathBuf>, Option<UndoEntry>, usize) {
    let mut affected = Vec::with_capacity(res.moved.len() * 2 + 1);
    let focus = res.moved.first().map(|(_, to)| to.clone());
    for (from, to) in &res.moved {
        affected.push(from.clone());
        affected.push(to.clone());
    }
    if !res.moved.is_empty() {
        affected.push(dest_dir.to_path_buf());
    }
    let count = res.moved.len();
    (affected, focus, res.undo, count)
}

fn unpack_copy_outcome(
    res: file_ops::CopyOutcome,
    dest_dir: &Path,
) -> (Vec<PathBuf>, Option<PathBuf>, Option<UndoEntry>, usize) {
    let focus = res.created.first().cloned();
    let count = res.created.len();
    let mut affected = res.created;
    if count > 0 {
        affected.push(dest_dir.to_path_buf());
    }
    (affected, focus, res.undo, count)
}

fn undo_paths_to_release(entry: &UndoEntry) -> Vec<PathBuf> {
    match entry {
        UndoEntry::Moved { pairs, .. } => {
            pairs.iter().map(|(_, current)| current.clone()).collect()
        }
        UndoEntry::Renamed { to, .. } => vec![to.clone()],
        UndoEntry::Copied { created, .. } => created.clone(),
        UndoEntry::CreatedFolder { path } => vec![path.clone()],
        UndoEntry::Trashed { .. } => Vec::new(),
    }
}

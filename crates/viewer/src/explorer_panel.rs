//! The explorer pane: the folder tree and the controls around it.
//!
//! Top to bottom: filter input and kind control (`filter_bar.rs`), column
//! header (`columns/header.rs`), the tree with a selection bar floating over
//! it (`selection_bar.rs`), Smart Views and Concepts (`smart_views.rs`), and
//! a persistent footer holding Add Folder, Index Settings, and live activity
//! (`content/`). With no folder the pane shows an empty dropzone above the
//! same footer.

mod content;
mod filter_bar;
mod scroll;
mod selection_bar;
mod smart_views;

use std::cell::Cell;
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;

use explorer::{Explorer, HeldNode, Kind, NodeId};
use gpui_kit::assets::IconName as Icons;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::empty::{
    Empty, EmptyContent, EmptyDescription, EmptyHeader, EmptyMedia, EmptyMediaVariant, EmptyTitle,
};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::menu::ContextMenuExt as _;
use gpui_kit::component::progress::Progress;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, AppContext as _, Bounds, Context, DragMoveEvent, Entity, EventEmitter,
    FocusHandle, Focusable, IntoElement, ParentElement as _, Pixels, Point, Render, Role,
    ScrollEvent, ScrollStrategy, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, TestSupportExt as _, UniformListScrollHandle, WeakEntity, Window, canvas,
    container_query, div, point, prelude::*, px, uniform_list,
};

use crate::app::AppView;
use crate::context_menu::IndexMenuActions;
use crate::drag::DraggedItems;

use crate::keys::{
    AddFolder, CancelRename, ClearFilter, Collapse, EXPLORER, EXPLORER_BODY, Expand, FocusFirst,
    FocusLast, FocusNext, FocusNextPage, FocusPrevious, FocusPreviousPage, ManageContentSearch,
    RemoveFolder, ShowFile, ToggleCheck,
};
use crate::row::TreeRow;
use crate::state::{AppState, DrawnRow, FileOpRequest, Motion, RowAction, StateEvent};

#[cfg(test)]
pub(crate) use content::WorkerBarrier;
pub(crate) use content::{DoneGuard, IndexEvent, ModelDownloadState, SearchHold, WorkerDone};
use selection_bar::SelectionBar;
pub(crate) use selection_bar::{grouped, grouped_u64};

/// Rows a page key moves when the tree has not been laid out yet.
const FALLBACK_PAGE: usize = 10;

const COMPACT_FOOTER_WIDTH: f32 = 244.0;

/// The part of the explorer pane that holds keyboard focus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExplorerFocus {
    /// The filter input.
    Filter,
    /// The tree, or the pane's body when there is no tree.
    Tree,
}

/// Target top-level folder insertion line during a folder reorder or external drop (`STR-53`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DropIndicator {
    /// Top-level folder insertion slot (`0..=folders.len()`).
    slot: usize,
    /// Visible row boundary where the horizontal indicator line draws (`0..=rows.len()`).
    row_index: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FolderDropTarget {
    node: HeldNode,
    copy: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DragFolderProbe {
    version: (u64, u64),
    dragged: Option<HeldNode>,
    row_ix: usize,
    copy: bool,
}

struct InlineRename {
    path: PathBuf,
    original_name: String,
    input: Entity<InputState>,
    _sub: Subscription,
}

/// The explorer pane. Owns keyboard focus for the tree, the filter input's
/// state and the tree's scroll position; everything else lives in
/// [`AppState`].
pub(crate) struct ExplorerPanel {
    state: Entity<AppState>,
    focus_handle: FocusHandle,
    stage_focus: FocusHandle,
    filter: Entity<InputState>,
    scroll: UniformListScrollHandle,
    scroll_physics: scroll::TreeScrollPhysics,
    /// Rendered bounds of `#tree`, used to map drop coordinates to folder slots (`STR-53`).
    tree_bounds: Rc<Cell<Bounds<Pixels>>>,
    /// Active top-level insertion line while dragging a folder or external drop over `#tree`.
    drop_indicator: Option<DropIndicator>,
    drop_folder: Option<FolderDropTarget>,
    drag_folder_probe: Option<DragFolderProbe>,
    inline_rename: Option<InlineRename>,
    /// Whether the focus ring shows: set by a key press that moves or lands
    /// focus in the tree, cleared by any pointer press in the pane.
    ring: bool,
    /// Which `("row", index)` element the pointer is over.
    hovered_row: Option<usize>,
    content: content::Content,
    smart_views: smart_views::SmartViewsUi,
    _subscriptions: [Subscription; 4],
}

impl EventEmitter<IndexEvent> for ExplorerPanel {}

impl std::fmt::Debug for ExplorerPanel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExplorerPanel")
            .field("ring", &self.ring)
            .finish_non_exhaustive()
    }
}

impl Focusable for ExplorerPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ExplorerPanel {
    pub(crate) fn new(
        state: Entity<AppState>,
        stage_focus: FocusHandle,
        session: &crate::Session,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // A restored filter shows in the input from the start.
        let query = state.read(cx).query().to_owned();
        let filter = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Filter")
                .default_value(query)
        });
        let scroll = UniformListScrollHandle::new();
        let probe = scroll.clone();
        state.update(cx, |state, _| {
            state.probe_top_row(Rc::new(move |rows| top_index(&probe, rows)));
        });
        let content = content::Content::new(session, cx);
        let subscriptions = [
            cx.subscribe(
                &state,
                |this, _, event: &crate::state::LibraryChange, cx| this.library_changed(event, cx),
            ),
            cx.observe(&state, |_, _, cx| cx.notify()),
            cx.subscribe_in(
                &state,
                window,
                |this, _, event: &StateEvent, window, cx| match event {
                    StateEvent::RowsReplaced => {
                        this.scroll_physics.stop_coast();
                        this.reveal_focus(cx);
                        this.sync_priority_focus(cx);
                    }
                    StateEvent::CurrentMoved => {
                        this.scroll_physics.stop_coast();
                        this.reveal_current(cx);
                        this.sync_priority_focus(cx);
                    }
                    StateEvent::TopRow(row) => {
                        this.scroll_physics.stop_coast();
                        // Strict: at the top even when it is already on screen.
                        this.scroll.scroll_to_item_strict(*row, ScrollStrategy::Top);
                    }
                    StateEvent::RowsMoved {
                        top,
                        rows_before,
                        focus_before,
                    } => {
                        this.scroll_physics.stop_coast();
                        this.rows_moved(*top, *rows_before, *focus_before, cx);
                    }
                    StateEvent::FilterSynced => {
                        let query = this.state.read(cx).query().to_owned();
                        this.filter.update(cx, |input, cx| {
                            if input.value().as_ref() != query {
                                input.set_value(query, window, cx);
                            }
                        });
                    }
                    StateEvent::InlineRenamePending => {
                        if let Some(path) = this
                            .state
                            .update(cx, |state, _| state.take_pending_inline_rename())
                            && !AppView::editing_text_or_dialog(window, cx)
                            && !this.begin_inline_rename(path.clone(), window, cx)
                        {
                            this.state.update(cx, |_, cx| {
                                AppState::request_file_op(FileOpRequest::Rename(path), cx);
                            });
                        }
                    }
                    // The gallery's, search's, and the window's own.
                    StateEvent::RevealTile
                    | StateEvent::FolderAdded
                    | StateEvent::SearchOpened
                    | StateEvent::FindSimilarRequested
                    | StateEvent::SearchRestored
                    | StateEvent::SmartViewRequested
                    | StateEvent::ConceptRequested => {}
                },
            ),
            cx.subscribe(&filter, |this, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let text = input.read(cx).value();
                    this.state
                        .update(cx, |state, cx| state.set_query(&text, cx));
                }
            }),
        ];
        Self {
            state,
            focus_handle: cx.focus_handle(),
            stage_focus,
            filter,
            scroll,
            scroll_physics: scroll::TreeScrollPhysics::default(),
            tree_bounds: Rc::new(Cell::new(Bounds::default())),
            drop_indicator: None,
            drop_folder: None,
            drag_folder_probe: None,
            inline_rename: None,
            ring: false,
            hovered_row: None,
            content,
            smart_views: smart_views::SmartViewsUi::default(),
            _subscriptions: subscriptions,
        }
    }

    // Focus, for the panes' Tab order and ⌘F

    /// Which part of the pane holds keyboard focus, if any.
    pub(crate) fn focused(&self, window: &Window, cx: &App) -> Option<ExplorerFocus> {
        if self.filter.focus_handle(cx).contains_focused(window, cx) {
            Some(ExplorerFocus::Filter)
        } else if self.focus_handle.contains_focused(window, cx) {
            Some(ExplorerFocus::Tree)
        } else {
            None
        }
    }

    /// Whether the filter input is on screen: anything but the "Add
    /// Folder" state.
    pub(crate) fn filter_on_screen(&self, cx: &App) -> bool {
        !self.state.read(cx).is_empty()
    }

    /// Focuses the filter input with its text selected, so typing replaces
    /// the query.
    pub(crate) fn focus_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.filter_on_screen(cx) {
            return;
        }
        self.filter.update(cx, |input, cx| {
            input.focus(window, cx);
            input.select_all(window, cx);
        });
    }

    /// Focuses the tree from the keyboard: the focus ring shows.
    pub(crate) fn focus_tree(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle, cx);
        let row = self.state.read(cx).focus_index();
        self.after_key(row, cx);
    }

    // Keys: each moves or changes the focus row, shows the ring and keeps
    // the focus row on screen.

    fn focus_previous(&mut self, _: &FocusPrevious, _: &mut Window, cx: &mut Context<Self>) {
        self.move_focus(Motion::Up(1), cx);
    }

    fn focus_next(&mut self, _: &FocusNext, _: &mut Window, cx: &mut Context<Self>) {
        self.move_focus(Motion::Down(1), cx);
    }

    fn focus_first(&mut self, _: &FocusFirst, _: &mut Window, cx: &mut Context<Self>) {
        self.move_focus(Motion::First, cx);
    }

    fn focus_last(&mut self, _: &FocusLast, _: &mut Window, cx: &mut Context<Self>) {
        self.move_focus(Motion::Last, cx);
    }

    fn focus_previous_page(
        &mut self,
        _: &FocusPreviousPage,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let page = self.page(cx);
        self.move_focus(Motion::Up(page), cx);
    }

    fn focus_next_page(&mut self, _: &FocusNextPage, _: &mut Window, cx: &mut Context<Self>) {
        let page = self.page(cx);
        self.move_focus(Motion::Down(page), cx);
    }

    /// The one step behind the six focus keys.
    fn move_focus(&mut self, motion: Motion, cx: &mut Context<Self>) {
        let row = self
            .state
            .update(cx, |state, cx| state.move_focus(motion, cx));
        self.after_key(row, cx);
    }

    fn expand(&mut self, _: &Expand, _: &mut Window, cx: &mut Context<Self>) {
        let row = self.state.update(cx, AppState::expand);
        self.after_key(row, cx);
    }

    fn collapse(&mut self, _: &Collapse, _: &mut Window, cx: &mut Context<Self>) {
        let row = self.state.update(cx, AppState::collapse);
        self.after_key(row, cx);
    }

    fn toggle_check(&mut self, _: &ToggleCheck, _: &mut Window, cx: &mut Context<Self>) {
        self.state.update(cx, AppState::toggle_focus_check);
        let row = self.state.read(cx).focus_index();
        self.after_key(row, cx);
    }

    fn show_file(&mut self, _: &ShowFile, window: &mut Window, cx: &mut Context<Self>) {
        self.state.update(cx, AppState::show_focus);
        if self.state.read(cx).stage_view() == crate::StageView::Folder {
            window.focus(&self.stage_focus, cx);
        }
        let row = self.state.read(cx).focus_index();
        self.after_key(row, cx);
    }

    /// ⌘⌫ in the tree: removes the focused top-level row, a folder or a
    /// file opened on its own.
    fn remove_folder(&mut self, _: &RemoveFolder, _: &mut Window, cx: &mut Context<Self>) {
        self.state.update(cx, AppState::remove_focus_folder);
        let row = self.state.read(cx).focus_index();
        self.after_key(row, cx);
    }

    /// Esc in the tree: clears the filter, the query and the kind.
    fn clear_filter(&mut self, _: &ClearFilter, window: &mut Window, cx: &mut Context<Self>) {
        if self.smart_views.confirm_delete_concept.take().is_some() {
            cx.notify();
            return;
        }
        if self
            .state
            .read(cx)
            .explorer()
            .is_some_and(Explorer::is_filter_active)
        {
            self.show_everything(window, cx);
        } else {
            let _cleared = self.state.update(cx, AppState::clear_cut_clipboard);
        }
        let row = self.state.read(cx).focus_index();
        self.after_key(row, cx);
    }

    fn show_everything(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.update(cx, AppState::clear_filter);
        self.filter
            .update(cx, |input, cx| input.set_value("", window, cx));
    }

    fn after_key(&mut self, row: Option<usize>, cx: &mut Context<Self>) {
        self.scroll_physics.stop_coast();
        if let Some(row) = row {
            self.scroll.scroll_to_item(row, ScrollStrategy::Nearest);
        }
        self.ring = true;
        cx.notify();
    }

    /// Keeps the focus row on screen after the rows were rebuilt.
    fn reveal_focus(&mut self, cx: &mut Context<Self>) {
        if let Some(row) = self.state.read(cx).focus_index() {
            self.scroll.scroll_to_item(row, ScrollStrategy::Nearest);
        }
    }

    /// After a change of folders: the row that was at the top stays there,
    /// moved by as many rows as it moved, sub-row offset and all; a focus
    /// row that was on screen stays on screen, untouched if it kept its
    /// place below the top row. With no top row to keep, the focus row is
    /// kept on screen as after any rebuild.
    fn rows_moved(
        &mut self,
        top: Option<(usize, usize)>,
        rows_before: usize,
        focus_before: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        let Some((from, to)) = top else {
            return self.reveal_focus(cx);
        };
        if from != to
            && let Some(height) = row_height(&self.scroll, rows_before)
        {
            let handle = &self.scroll.0.borrow().base_handle;
            let offset = handle.offset();
            handle.set_offset(point(offset.x, offset.y - height * rows_between(from, to)));
        }
        // A focus row on screen that kept its place below the top row is
        // where it was; one that moved is brought back into view.
        let page = page_rows(&self.scroll, rows_before).unwrap_or(FALLBACK_PAGE);
        let focus_now = self.state.read(cx).focus_index();
        let was_shown = focus_before.filter(|focus| (from..from + page).contains(focus));
        if let Some(before) = was_shown
            && focus_now.is_none_or(|now| now.wrapping_sub(to) != before - from)
        {
            self.reveal_focus(cx);
        }
    }

    /// Keeps the stage's file on screen while the stage's keys move it: the
    /// row scrolls into view if it is a row. A file inside a closed folder
    /// or hidden by the filter stays out of sight; nothing opens.
    fn reveal_current(&mut self, cx: &mut Context<Self>) {
        let state = self.state.read(cx);
        let row = state
            .current_node()
            .and_then(|(explorer, current)| explorer.row_of(current));
        if let Some(row) = row {
            self.scroll.scroll_to_item(row, ScrollStrategy::Nearest);
        }
    }

    /// Empties the filter input and the query.
    fn clear_query(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.filter
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.state.update(cx, |state, cx| state.set_query("", cx));
    }

    /// How many whole rows fit in the tree's viewport, from the last layout.
    fn page(&self, cx: &App) -> usize {
        let rows = self
            .state
            .read(cx)
            .explorer()
            .map_or(0, |explorer| explorer.rows().len());
        page_rows(&self.scroll, rows).unwrap_or(FALLBACK_PAGE)
    }

    // Pointer

    /// A press on a row the last frame drew. It does nothing when the row
    /// is gone since: input arrives before the next frame.
    fn row_action(
        &mut self,
        row: DrawnRow,
        action: RowAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.scroll_physics.stop_coast();
        if self
            .state
            .update(cx, |state, cx| state.row_action(row, action, cx))
        {
            let enter = matches!(action, RowAction::Open);
            window.focus(
                if enter {
                    &self.stage_focus
                } else {
                    &self.focus_handle
                },
                cx,
            );
        }
    }

    fn hover(&mut self, index: usize, hovered: bool, cx: &mut Context<Self>) {
        let now = match (hovered, self.hovered_row) {
            (true, _) => Some(index),
            (false, Some(was)) if was == index => None,
            (false, was) => was,
        };
        if now != self.hovered_row {
            self.hovered_row = now;
            cx.notify();
        }
    }

    pub(crate) fn begin_inline_rename(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some((row, is_dir)) = self
            .state
            .update(cx, |state, cx| state.reveal_path_for_rename(&path, cx))
        else {
            return false;
        };
        self.scroll.scroll_to_item(row, ScrollStrategy::Nearest);
        let original_name = crate::file_ops::display_name(&path);
        let stem_end = crate::file_ops::stem_selection_end(&original_name, is_dir);
        let input = cx.new(|cx| {
            let mut state = InputState::new(window, cx).default_value(original_name.clone());
            state.focus(window, cx);
            state.set_selections(vec![(0..stem_end, false)], cx);
            state
        });
        let sub =
            cx.subscribe_in(
                &input,
                window,
                |this, _, event: &InputEvent, window, cx| match event {
                    InputEvent::PressEnter { .. } => this.commit_inline_rename(window, cx),
                    InputEvent::Blur => this.blur_inline_rename(window, cx),
                    InputEvent::Change | InputEvent::Focus => {}
                },
            );
        self.inline_rename = Some(InlineRename {
            path,
            original_name,
            input,
            _sub: sub,
        });
        cx.notify();
        true
    }

    fn commit_inline_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(active) = self.inline_rename.take() else {
            return;
        };
        let value = active.input.read(cx).value().to_string();
        window.focus(&self.focus_handle, cx);
        self.ring = true;
        cx.notify();
        if !value.is_empty() && value != active.original_name {
            self.state.update(cx, |_, cx| {
                AppState::request_file_op(
                    FileOpRequest::CommitRename {
                        path: active.path,
                        new_name: value,
                    },
                    cx,
                );
            });
        }
    }

    fn blur_inline_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(active) = self.inline_rename.take() else {
            return;
        };
        let value = active.input.read(cx).value().to_string();
        cx.notify();
        if !value.is_empty() && value != active.original_name {
            self.state.update(cx, |_, cx| {
                AppState::request_file_op(
                    FileOpRequest::CommitRename {
                        path: active.path,
                        new_name: value,
                    },
                    cx,
                );
            });
        } else {
            let _ = window;
        }
    }

    fn cancel_inline_rename(
        &mut self,
        _: &CancelRename,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.inline_rename.take().is_some() {
            window.focus(&self.focus_handle, cx);
            self.ring = true;
            cx.notify();
        }
    }

    /// Any pointer press in the pane, or on the window's title bar, hides
    /// the focus ring.
    pub(crate) fn pointer_down(&mut self, cx: &mut Context<Self>) {
        self.scroll_physics.stop_coast();
        if self.ring {
            self.ring = false;
            cx.notify();
        }
    }

    /// Updates the top-level folder insertion indicator while an external file
    /// drag hovers over the window (`STR-53`).
    pub(crate) fn update_external_drop(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let next = self.drop_indicator_at(position, None, cx);
        if next != self.drop_indicator {
            self.drop_indicator = next;
            cx.notify();
        }
    }

    /// Clears any active folder drop indicator.
    pub(crate) fn clear_external_drop(&mut self, cx: &mut Context<Self>) {
        if self.drop_indicator.take().is_some() {
            cx.notify();
        }
    }

    /// Returns the top-level folder insertion slot for an external drop at
    /// `position` (if inside `#tree`), clearing the indicator.
    pub(crate) fn take_external_drop_slot(
        &mut self,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) -> Option<usize> {
        let slot = self
            .drop_indicator_at(position, None, cx)
            .or(self.drop_indicator)
            .map(|indicator| indicator.slot);
        if self.drop_indicator.take().is_some() {
            cx.notify();
        }
        slot
    }

    fn drop_indicator_at(
        &self,
        position: Point<Pixels>,
        moving_folder: Option<HeldNode>,
        cx: &App,
    ) -> Option<DropIndicator> {
        let explorer = self.state.read(cx).explorer()?;
        drop_indicator_for(
            position,
            self.tree_bounds.get(),
            &self.scroll,
            explorer,
            moving_folder.and_then(|moving| explorer.tree().node(moving)),
        )
    }

    fn folder_drop_target_at(
        &self,
        row_ix: usize,
        dragged: &DraggedItems,
        copy: bool,
        cx: &App,
    ) -> Option<FolderDropTarget> {
        let state = self.state.read(cx);
        let explorer = state.explorer()?;
        let tree = explorer.tree();
        let id = *explorer.rows().get(row_ix)?;
        if tree.kind(id) != Kind::Dir {
            return None;
        }
        let dest_dir = tree.abs_path(id);
        if !dest_dir.is_absolute() {
            return None;
        }
        dragged
            .can_drop_into_dir(id, &dest_dir, copy, state)
            .then(|| FolderDropTarget {
                node: tree.hold(id),
                copy,
            })
    }

    fn render_drop_indicator(&self, rows: usize, cx: &App) -> Option<AnyElement> {
        let indicator = self.drop_indicator?;
        let bounds = self.tree_bounds.get();
        if bounds.size.height <= px(1.) {
            return None;
        }
        let h = row_height(&self.scroll, rows).unwrap_or(px(28.));
        let scroll_y = self.scroll.0.borrow().base_handle.offset().y;
        #[expect(
            clippy::cast_precision_loss,
            reason = "visible row index converts cleanly to pixel offset"
        )]
        let raw_y = h * (indicator.row_index as f32) + scroll_y;
        let max_y = (bounds.size.height - px(2.)).max(px(0.));
        let y = raw_y.clamp(px(0.), max_y);
        let color = cx.theme().primary;

        Some(
            div()
                .id("drop-indicator")
                .test_support()
                .absolute()
                .left_2()
                .right_2()
                .top(y)
                .h(px(2.))
                .rounded_full()
                .bg(color)
                .child(
                    div()
                        .absolute()
                        .left(px(-3.))
                        .top(px(-2.))
                        .size(px(6.))
                        .rounded_full()
                        .bg(color),
                )
                .into_any_element(),
        )
    }

    // Rendering

    fn render_rows(
        &mut self,
        range: Range<usize>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Vec<TreeRow> {
        let state_entity = self.state.clone();
        let panel = cx.weak_entity();
        let state = self.state.read(cx);
        let Some(explorer) = state.explorer() else {
            return Vec::new();
        };
        let ring = self.ring && self.focus_handle.is_focused(window);
        let (current, focus, hovered, any_selected) = (
            state.current(),
            state.focus(),
            self.hovered_row,
            state.selected_count() > 0,
        );
        let drop_folder_node = self.drop_folder.map(|target| target.node);
        let rename_target = self
            .inline_rename
            .as_ref()
            .map(|r| (r.path.as_path(), r.input.clone()));
        range
            .filter_map(|ix| Some((ix, explorer.row(ix)?)))
            .map(|(ix, row)| {
                let id = row.id;
                let node = explorer.tree().hold(id);
                let drawn = DrawnRow { ix, node };
                let folder = state.is_folder_row(node);
                let abs_path = explorer.tree().abs_path(id);
                let is_cut = state.is_path_cut(&abs_path);
                let rename_input = rename_target
                    .as_ref()
                    .filter(|(target_path, _)| *target_path == abs_path.as_path())
                    .map(|(_, input)| input.clone());
                let index = id.index();
                let is_hovered = hovered == Some(index);
                // Focused as the ring shows it: after a key press.
                let shown = is_hovered || (ring && focus == Some(node));
                let (menu_state, menu_panel) = (state_entity.clone(), panel.clone());
                TreeRow::new(
                    &row,
                    cx.listener(move |this, action: &RowAction, window, cx| {
                        this.row_action(drawn, *action, window, cx);
                    }),
                )
                .current(current == Some(node))
                .cut(is_cut)
                .drop_target(drop_folder_node == Some(node))
                .inline_rename(rename_input)
                .reveal_check(is_hovered || any_selected)
                .focused(focus == Some(node), ring)
                .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                    this.hover(index, *hovered, cx);
                }))
                .drag(
                    (explorer.tree().is_joined() || explorer.tree().root_path().is_absolute())
                        .then(|| {
                            DraggedItems::for_node(
                                state_entity.clone(),
                                explorer.tree(),
                                node,
                                folder,
                            )
                        }),
                )
                .context_menu(move |menu, _, cx| {
                    let actions = Self::index_menu_actions(&menu_panel, node, cx);
                    crate::context_menu::build_node_menu(menu, &menu_state, node, actions, cx)
                })
                .when(folder, |row| {
                    row.tooltip(state.folder_tooltip(node)).removable(shown)
                })
            })
            .collect()
    }

    fn index_menu_actions(panel: &WeakEntity<Self>, node: HeldNode, cx: &App) -> IndexMenuActions {
        let Some(shown) = panel.upgrade() else {
            return IndexMenuActions::default();
        };
        let this = shown.read(cx);
        let state = this.state.read(cx);
        let Some(tree) = state.explorer().map(Explorer::tree) else {
            return IndexMenuActions::default();
        };
        let Some(folder) = tree.node(node).filter(|id| tree.kind(*id).is_folder()) else {
            return IndexMenuActions::default();
        };
        let path = tree.abs_path(folder);
        let reindex = this.can_reindex(&path, cx).then(|| {
            let panel = panel.clone();
            let path = path.clone();
            Rc::new(move |cx: &mut App| {
                let _alive = panel.update(cx, |this, cx| this.reindex_folder(&path, cx));
            }) as crate::context_menu::MenuHandler
        });
        let has_index_model = this.has_installed_model();
        let toggle_exclude = (!state.is_folder_row(node))
            .then(|| this.index_owner(&path, cx))
            .flatten()
            .and_then(|root| {
                let rel = path
                    .strip_prefix(&root)
                    .ok()?
                    .to_string_lossy()
                    .into_owned();
                let clean = crate::FolderIndexPolicy::normalize_rel(&rel)?;
                let policy = this.folder_policy(&root);
                let covering = policy.excluding_ancestor(&clean).map(str::to_owned);
                let excluded = covering.is_some();
                if !has_index_model && !excluded {
                    return None;
                }
                let label = match covering.as_deref() {
                    Some(ancestor) if ancestor != clean => {
                        let ancestor_name = ancestor.rsplit('/').next().unwrap_or(ancestor);
                        format!("Include '{ancestor_name}' in Index")
                    }
                    Some(_) => "Include in Index".to_owned(),
                    None => "Exclude from Index".to_owned(),
                };
                let target_rel = covering.unwrap_or(clean);
                let panel = panel.clone();
                let handler: crate::context_menu::MenuHandler = Rc::new(move |cx: &mut App| {
                    let _alive = panel.update(cx, |this, cx| {
                        if excluded {
                            this.include_subfolder_in_index(&root, &target_rel, cx);
                        } else {
                            this.exclude_subfolder_from_index(&root, &target_rel, cx);
                        }
                    });
                });
                Some((label, handler))
            });
        IndexMenuActions {
            reindex,
            toggle_exclude,
        }
    }

    /// The tree, with the selection bar floating over its bottom while
    /// anything is checked. The list gains bottom padding while the bar
    /// shows, so the last row can scroll clear of it; no row moves.
    fn render_tree(
        &self,
        explorer: &Explorer,
        label: SharedString,
        selected: usize,
        cx: &Context<Self>,
    ) -> AnyElement {
        let rows_len = explorer.rows().len();
        let empty_filter = rows_len == 0 && explorer.is_filter_active();
        let bounds_slot = Rc::clone(&self.tree_bounds);
        let bounds_probe = canvas(
            move |bounds, _, _| {
                bounds_slot.set(bounds);
            },
            |_, (), _, _| {},
        )
        .absolute()
        .inset_0();
        let indicator = self.render_drop_indicator(rows_len, cx);
        let menu_state = self.state.clone();

        let tree = div()
            .id("tree")
            .test_support()
            .role(Role::Tree)
            .aria_label(label)
            .track_focus(&self.focus_handle)
            .key_context(EXPLORER)
            .on_action(cx.listener(Self::focus_previous))
            .on_action(cx.listener(Self::focus_next))
            .on_action(cx.listener(Self::focus_first))
            .on_action(cx.listener(Self::focus_last))
            .on_action(cx.listener(Self::focus_previous_page))
            .on_action(cx.listener(Self::focus_next_page))
            .on_action(cx.listener(Self::expand))
            .on_action(cx.listener(Self::collapse))
            .on_action(cx.listener(Self::toggle_check))
            .on_action(cx.listener(Self::show_file))
            .on_action(cx.listener(Self::clear_filter))
            .on_action(cx.listener(Self::cancel_inline_rename))
            .on_action(cx.listener(Self::remove_folder))
            .on_scroll(cx.listener(Self::handle_tree_scroll))
            .relative()
            .size_full()
            .child(bounds_probe)
            .map(|tree| {
                if empty_filter {
                    tree.child(Self::render_filter_empty(cx))
                } else {
                    tree.child(
                        uniform_list(
                            "rows",
                            rows_len,
                            cx.processor(|this, range, window, cx| {
                                this.render_rows(range, window, cx)
                            }),
                        )
                        .track_scroll(&self.scroll)
                        .size_full()
                        .when(selected > 0, |list| list.pb(SelectionBar::clearance())),
                    )
                    .vertical_scrollbar(&self.scroll)
                }
            })
            .children(indicator)
            .context_menu(move |menu, _, cx| {
                crate::context_menu::build_explorer_menu(menu, &menu_state, cx)
            });

        div()
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .on_drag_move::<DraggedItems>(cx.listener(Self::handle_tree_drag_move))
            .on_drop::<DraggedItems>(cx.listener(Self::handle_tree_drop))
            .child(tree)
            .when(selected > 0, |area| {
                let can_mutate = self.state.read(cx).has_non_top_level_selected();
                area.child(Self::render_selection_bar(selected, can_mutate, cx))
            })
            .into_any_element()
    }

    fn handle_tree_scroll(
        &mut self,
        event: &ScrollEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rows_len = self
            .state
            .read(cx)
            .explorer()
            .map_or(0, |explorer| explorer.rows().len());
        let Some(metrics) = self.scroll_metrics(rows_len, window) else {
            self.scroll_physics.stop_coast();
            return;
        };
        let now = cx.background_executor().now();
        let outcome = self.scroll_physics.on_scroll(event, metrics, now);
        let at_wall = if outcome.extra_y.abs() > 0.01 {
            let (moved, wall) = self.apply_tree_scroll_delta(outcome.extra_y, metrics.max_scroll);
            if moved {
                cx.notify();
            }
            wall
        } else {
            false
        };
        if at_wall {
            self.scroll_physics.stop_coast();
        } else if outcome.start_coast {
            self.schedule_scroll_coast(window, cx);
        }
    }

    fn scroll_metrics(&self, rows_len: usize, window: &Window) -> Option<scroll::ScrollMetrics> {
        let state = self.scroll.0.borrow();
        let max_scroll = state.base_handle.max_offset().y.as_f32();
        if max_scroll <= 0.0 {
            return None;
        }
        let viewport_height = state.base_handle.bounds().size.height.as_f32();
        drop(state);
        let row_height = row_height(&self.scroll, rows_len).map_or(28.0, Pixels::as_f32);
        Some(scroll::ScrollMetrics {
            row_height,
            line_height: window.line_height().as_f32(),
            viewport_height,
            max_scroll,
        })
    }

    fn apply_tree_scroll_delta(&self, delta_y: f32, max_scroll: f32) -> (bool, bool) {
        let handle = &self.scroll.0.borrow().base_handle;
        let offset = handle.offset();
        let clamped_current = offset.y.clamp(px(-max_scroll), px(0.));
        let next_y = (offset.y + px(delta_y)).clamp(px(-max_scroll), px(0.));
        let moved = (next_y - clamped_current).abs() >= px(0.05);
        if (next_y - offset.y).abs() >= px(0.05) {
            handle.set_offset(point(offset.x, next_y));
        }
        let at_wall = (delta_y < 0.0 && next_y <= px(-max_scroll + 0.05))
            || (delta_y > 0.0 && next_y >= px(-0.05));
        (moved, at_wall)
    }

    fn schedule_scroll_coast(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.scroll_physics.mark_coast_scheduled();
        let weak = cx.weak_entity();
        window.on_next_frame(move |window, cx| {
            let _alive = weak.update(cx, |this, cx| this.step_scroll_coast(window, cx));
        });
    }

    fn step_scroll_coast(&mut self, window: &Window, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        let Some(delta_y) = self.scroll_physics.step_coast(now) else {
            return;
        };
        let max_scroll = self.scroll.0.borrow().base_handle.max_offset().y.as_f32();
        if max_scroll <= 0.0 {
            self.scroll_physics.stop_coast();
            return;
        }
        let (moved, at_wall) = self.apply_tree_scroll_delta(delta_y, max_scroll);
        if moved {
            cx.notify();
        }
        if !moved || at_wall {
            self.scroll_physics.stop_coast();
        } else if self.scroll_physics.has_coast() {
            self.schedule_scroll_coast(window, cx);
        }
    }

    fn handle_tree_drag_move(
        &mut self,
        event: &DragMoveEvent<DraggedItems>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let dragged = event.drag(cx);
        if dragged.reorders() {
            self.drag_folder_probe = None;
            let next = dragged
                .reordered_folder(self.state.read(cx))
                .and_then(|top| self.drop_indicator_at(event.event.position, Some(top), cx));
            if next != self.drop_indicator || self.drop_folder.take().is_some() {
                self.drop_indicator = next;
                cx.notify();
            }
        } else {
            let copy = if cfg!(target_os = "macos") {
                event.event.modifiers.alt
            } else {
                event.event.modifiers.control
            };
            let (row_ix, version) = {
                let state = self.state.read(cx);
                let row_ix = state.explorer().and_then(|explorer| {
                    row_index_at(
                        event.event.position,
                        self.tree_bounds.get(),
                        &self.scroll,
                        explorer,
                    )
                });
                (row_ix, state.gallery_version())
            };
            let Some(row_ix) = row_ix else {
                self.drag_folder_probe = None;
                if self.drop_folder.take().is_some() || self.drop_indicator.take().is_some() {
                    cx.notify();
                }
                return;
            };
            let probe = DragFolderProbe {
                version,
                dragged: dragged.node(),
                row_ix,
                copy,
            };
            if self.drag_folder_probe == Some(probe) && self.drop_indicator.is_none() {
                return;
            }
            self.drag_folder_probe = Some(probe);
            let next = self.folder_drop_target_at(row_ix, dragged, copy, cx);
            if next != self.drop_folder || self.drop_indicator.take().is_some() {
                self.drop_folder = next;
                cx.notify();
            }
        }
    }

    fn handle_tree_drop(&mut self, dragged: &DraggedItems, _: &mut Window, cx: &mut Context<Self>) {
        self.drag_folder_probe = None;
        let indicator = self.drop_indicator.take();
        let folder_target = self.drop_folder.take();
        let reordered = dragged.reordered_folder(self.state.read(cx));
        if let (Some(top_id), Some(indicator)) = (reordered, indicator) {
            self.state.update(cx, |state, cx| {
                let _moved = state.move_folder(top_id, indicator.slot, cx);
            });
        } else if let Some(target) = folder_target {
            let dest_dir = self.state.read(cx).explorer().and_then(|explorer| {
                let tree = explorer.tree();
                Some(tree.abs_path(tree.node(target.node)?))
            });
            let sources = dragged.paths(cx);
            if let Some(dest_dir) = dest_dir
                && !sources.is_empty()
            {
                self.state.update(cx, |_, cx| {
                    AppState::request_file_op(
                        FileOpRequest::Transfer {
                            sources,
                            dest_dir,
                            is_move: !target.copy,
                        },
                        cx,
                    );
                });
            }
        }
        cx.notify();
    }

    fn render_selection_bar(selected: usize, can_mutate: bool, cx: &Context<Self>) -> SelectionBar {
        SelectionBar::new(
            selected,
            can_mutate,
            cx.listener(|_, _, window, cx| {
                window.dispatch_action(
                    gpui_kit::Action::boxed_clone(&crate::keys::CompareSelected),
                    cx,
                );
            }),
            cx.listener(|this, _, _, cx| {
                this.state.update(cx, |state, cx| {
                    let paths = state.selected_paths();
                    if !paths.is_empty() {
                        AppState::request_file_op(FileOpRequest::Copy(paths), cx);
                    }
                });
            }),
            cx.listener(|this, _, _, cx| {
                this.state.update(cx, |state, cx| {
                    let paths: Vec<_> = state
                        .selected_paths()
                        .into_iter()
                        .filter(|p| !state.is_top_level_path(p))
                        .collect();
                    if !paths.is_empty() {
                        AppState::request_file_op(FileOpRequest::MoveTo(paths), cx);
                    }
                });
            }),
            cx.listener(|this, _, _, cx| {
                this.state.update(cx, |state, cx| {
                    let paths: Vec<_> = state
                        .selected_paths()
                        .into_iter()
                        .filter(|p| !state.is_top_level_path(p))
                        .collect();
                    if !paths.is_empty() {
                        AppState::request_file_op(FileOpRequest::Trash(paths), cx);
                    }
                });
            }),
            cx.listener(|this, _, _, cx| this.state.update(cx, AppState::clear_selection)),
        )
    }

    /// The body when there is no tree. It holds keyboard focus in the tree's
    /// place, in its own key context: Tab, shift-Tab and ⌘F reach the root
    /// view, and the tree's keys have nothing to act on.
    fn render_without_tree(&self, content: Option<AnyElement>) -> AnyElement {
        let menu_state = self.state.clone();
        div()
            .id("explorer-body")
            .test_support()
            .track_focus(&self.focus_handle)
            .key_context(EXPLORER_BODY)
            .flex_1()
            .min_h_0()
            .w_full()
            .children(content)
            .context_menu(move |menu, _, cx| {
                crate::context_menu::build_explorer_menu(menu, &menu_state, cx)
            })
            .into_any_element()
    }

    fn render_empty(cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        div()
            .id("empty-folders")
            .test_support()
            .size_full()
            .p_4()
            .flex()
            .child(
                Empty::new()
                    .border_1()
                    .border_color(theme.sidebar_border)
                    .header(
                        EmptyHeader::new()
                            .media(
                                EmptyMedia::new()
                                    .with_variant(EmptyMediaVariant::Icon)
                                    .child(
                                        Icon::new(IconName::FolderOpen)
                                            .size_4()
                                            .text_color(theme.info),
                                    ),
                            )
                            .title(EmptyTitle::new().child("No Folders"))
                            .description(
                                EmptyDescription::new().text_xs().child("Drop folders here"),
                            ),
                    ),
            )
            .into_any_element()
    }

    /// Filter matches nothing: centered empty state with a Clear filter
    /// action.
    fn render_filter_empty(cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        div()
            .id("filter-empty")
            .test_support()
            .size_full()
            .flex()
            .child(
                Empty::new()
                    .header(
                        EmptyHeader::new()
                            .media(
                                EmptyMedia::new()
                                    .with_variant(EmptyMediaVariant::Icon)
                                    .child(
                                        Icon::new(IconName::Search)
                                            .size_4()
                                            .text_color(theme.muted_foreground),
                                    ),
                            )
                            .title(EmptyTitle::new().child("No matches")),
                    )
                    .content(
                        EmptyContent::new().child(
                            Button::new("clear-filter")
                                .small()
                                .label("Clear filter")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.show_everything(window, cx);
                                })),
                        ),
                    ),
            )
            .into_any_element()
    }
    fn render_footer(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let status = self
            .active_indexing_strip(cx)
            .or_else(|| self.download_activity(cx))
            .or_else(|| self.library_notice(cx))
            .or_else(|| {
                self.state.read(cx).folder_activity().map(|label| {
                    crate::title_bar::activity_label("folder-activity", label, cx)
                        .into_any_element()
                })
            });
        let progress_bar = self
            .library_progress_bar()
            .or_else(|| self.download_progress_bar())
            .or_else(|| {
                self.state
                    .read(cx)
                    .has_slow_delete()
                    .then_some(content::ActivityBar::Indeterminate)
            });
        let multi_row = self.library_is_active();
        v_flex()
            .id("sidebar-footer")
            .test_support()
            .relative()
            .flex_shrink_0()
            .w_full()
            .border_t_1()
            .border_color(theme.sidebar_border)
            .when_some(progress_bar, |footer, bar| {
                let indicator = match bar {
                    content::ActivityBar::Indeterminate => {
                        Progress::new("sidebar-activity-progress")
                            .loading(true)
                            .h(px(2.))
                    }
                    content::ActivityBar::Determinate(pct) => {
                        Progress::new("sidebar-activity-progress")
                            .value(pct)
                            .h(px(2.))
                    }
                };
                footer.child(div().absolute().left_0().right_0().top_0().child(indicator))
            })
            .when_some(status, |footer, status| {
                footer.child(
                    h_flex()
                        .id("sidebar-activity")
                        .test_support()
                        .w_full()
                        .min_w_0()
                        .when(multi_row, |row| row.min_h(px(40.)).py_1())
                        .when(!multi_row, Styled::h_7)
                        .px_2()
                        .gap_1()
                        .items_center()
                        .border_b_1()
                        .border_color(theme.sidebar_border)
                        .child(status),
                )
            })
            .child(div().w_full().h_7().child(container_query(|size, _, cx| {
                Self::render_footer_actions(size.width < px(COMPACT_FOOTER_WIDTH), cx)
            })))
    }

    fn render_footer_actions(compact: bool, cx: &App) -> impl IntoElement + use<> {
        let theme = cx.theme();
        h_flex()
            .size_full()
            .px_1p5()
            .gap_1()
            .items_center()
            .justify_between()
            .child(
                Button::new("add-folder")
                    .xsmall()
                    .ghost()
                    .icon(
                        Icon::new(Icons::FolderPlus)
                            .size_3()
                            .text_color(theme.sidebar_foreground),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.sidebar_foreground)
                            .child("Add Folder"),
                    )
                    .tooltip_with_action("Add Folder", &AddFolder, None)
                    .accessibility_label("Add Folder")
                    .on_click(|_, window, cx| {
                        window.dispatch_action(Box::new(AddFolder), cx);
                    }),
            )
            .child(
                Button::new("index-settings")
                    .xsmall()
                    .ghost()
                    .icon(
                        Icon::new(Icons::Database)
                            .size_3()
                            .text_color(theme.muted_foreground),
                    )
                    .when(!compact, |btn| {
                        btn.child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("Index Settings"),
                        )
                    })
                    .tooltip("Index Settings")
                    .accessibility_label("Index Settings")
                    .on_click(|_, window, cx| {
                        window.dispatch_action(Box::new(ManageContentSearch), cx);
                    }),
            )
    }
}

/// The row at the top of a list of `rows` rows scrolled by `scroll`, from
/// its last layout; `None` before it was laid out.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the quotient is a whole, non-negative row count, clamped below"
)]
fn top_index(scroll: &UniformListScrollHandle, rows: usize) -> Option<usize> {
    let height = row_height(scroll, rows)?;
    let scrolled = -scroll.0.borrow().base_handle.offset().y;
    let top = (scrolled / height).floor().max(0.) as usize;
    Some(top.min(rows.saturating_sub(1)))
}

/// How many whole rows of a list of `rows` rows fit in its viewport, from
/// its last layout: the list records its viewport and content heights, and
/// the content is one row height per row.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "`fit` is a whole, positive number of rows"
)]
fn page_rows(scroll: &UniformListScrollHandle, rows: usize) -> Option<usize> {
    let viewport = scroll.0.borrow().last_item_size?.item.height;
    let fit = (viewport / row_height(scroll, rows)?).floor();
    Some(if fit >= 1. { fit as usize } else { 1 })
}

/// `to - from` rows, as a multiplier of a row's height.
#[expect(
    clippy::cast_precision_loss,
    reason = "a row count past 2^24 only blurs a fraction of a row"
)]
fn rows_between(from: usize, to: usize) -> f32 {
    to as f32 - from as f32
}

/// One row's height in a list of `rows` rows, from its last layout.
#[expect(
    clippy::cast_precision_loss,
    reason = "a row count past 2^24 only blurs a fraction of a row"
)]
fn row_height(scroll: &UniformListScrollHandle, rows: usize) -> Option<Pixels> {
    let size = scroll.0.borrow().last_item_size?;
    (rows > 0).then(|| size.contents.height / rows as f32)
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "pointer position inside tree bounds maps cleanly to a non-negative visible row index"
)]
fn row_index_at(
    position: Point<Pixels>,
    tree_bounds: Bounds<Pixels>,
    scroll: &UniformListScrollHandle,
    explorer: &Explorer,
) -> Option<usize> {
    if tree_bounds.size.width <= px(1.)
        || tree_bounds.size.height <= px(1.)
        || !tree_bounds.contains(&position)
    {
        return None;
    }
    let rows = explorer.rows();
    if rows.is_empty() {
        return None;
    }
    let h = row_height(scroll, rows.len()).unwrap_or(px(28.));
    let scroll_y = scroll.0.borrow().base_handle.offset().y;
    let y_content = (position.y - tree_bounds.origin.y) - scroll_y;
    if y_content < px(0.) {
        return None;
    }
    let ix = (y_content.as_f32() / h.as_f32().max(1.0)).floor() as usize;
    (ix < rows.len()).then_some(ix)
}

/// Maps a window-space pointer `position` inside `tree_bounds` to the nearest
/// top-level folder insertion slot and visible row boundary (`STR-53`).
fn drop_indicator_for(
    position: Point<Pixels>,
    tree_bounds: Bounds<Pixels>,
    scroll: &UniformListScrollHandle,
    explorer: &Explorer,
    moving_folder: Option<NodeId>,
) -> Option<DropIndicator> {
    if tree_bounds.size.width <= px(1.)
        || tree_bounds.size.height <= px(1.)
        || !tree_bounds.contains(&position)
    {
        return None;
    }
    let tree = explorer.tree();
    let tops: Vec<NodeId> = tree.folders().collect();
    let rows = explorer.rows();
    if tops.is_empty() || rows.is_empty() {
        return None;
    }

    let mut spans: Vec<(usize, usize, usize)> = Vec::new();
    for (slot, &top) in tops.iter().enumerate() {
        // Whatever the sort, a folder's rows follow those of the folders before it.
        let row_ix = rows.partition_point(|&row| row < top);
        if rows.get(row_ix) == Some(&top) {
            if let Some(prev) = spans.last_mut() {
                prev.2 = row_ix;
            }
            spans.push((slot, row_ix, rows.len()));
        }
    }
    let first = *spans.first()?;

    let h = row_height(scroll, rows.len()).unwrap_or(px(28.));
    let scroll_y = scroll.0.borrow().base_handle.offset().y;
    let y_content = (position.y - tree_bounds.origin.y) - scroll_y;
    let row_pos = y_content.as_f32() / h.as_f32().max(1.0);

    #[expect(
        clippy::cast_precision_loss,
        reason = "visible row index converts cleanly to f32 for midpoint comparison"
    )]
    let candidate = if row_pos <= first.1 as f32 + 0.5 {
        DropIndicator {
            slot: first.0,
            row_index: first.1,
        }
    } else {
        let mut chosen = DropIndicator {
            slot: tops.len(),
            row_index: rows.len(),
        };
        for &(slot, start, end) in &spans {
            if row_pos < start as f32 + 0.5 {
                chosen = DropIndicator {
                    slot,
                    row_index: start,
                };
                break;
            }
            if row_pos < end as f32 {
                chosen = DropIndicator {
                    slot: slot + 1,
                    row_index: end,
                };
                break;
            }
        }
        chosen
    };

    if let Some(moving) = moving_folder
        && let Some(from) = tops.iter().position(|&top| top == moving)
        && (candidate.slot == from || candidate.slot == from + 1)
    {
        return None;
    }
    Some(candidate)
}

impl Render for ExplorerPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !cx.has_active_drag() {
            self.drop_indicator = None;
            self.drop_folder = None;
            self.drag_folder_probe = None;
        }
        let panel = v_flex()
            .size_full()
            .bg(cx.theme().sidebar)
            .capture_any_mouse_down(cx.listener(|this, _, _, cx| this.pointer_down(cx)));

        let state = self.state.read(cx);
        if state.is_empty() {
            return panel
                .child(self.render_without_tree(Some(Self::render_empty(cx))))
                .child(self.render_footer(cx));
        }
        // The header labels rows, so it shows only with a tree.
        let (header, body) = match state.explorer() {
            Some(explorer) => (
                Some(crate::columns::column_header(
                    "header",
                    explorer.sort(),
                    self.state.clone(),
                )),
                self.render_tree(explorer, state.title(), state.selected_count(), cx),
            ),
            None => (None, self.render_without_tree(None)),
        };

        panel
            .child(self.render_filter_bar(cx))
            .children(header)
            .child(body)
            .children(self.render_smart_views(cx))
            .children(self.render_concepts(cx))
            .child(self.render_footer(cx))
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AppContext as _, Focusable as _, TestAppContext};

    use crate::Session;
    use crate::testing::open_app;

    #[gpui_kit::test]
    fn a_new_folders_rename_never_interrupts_what_is_being_typed(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        for name in ["a.txt", "b.txt"] {
            std::fs::write(root.join(name), name).unwrap();
        }
        let (handle, view) = open_app(cx, root.clone(), Session::default());
        let (panel, state) = view.read_with(cx, |view, _| {
            (view.explorer().clone(), view.state().clone())
        });
        let landed = |cx: &mut TestAppContext| {
            state.update(cx, |state, cx| {
                state.set_pending_inline_rename(root.join("b.txt"));
                state.settle_pending_focus_path(&root, cx);
            });
            cx.run_until_parked();
        };

        let filter = panel.read_with(cx, |panel, _| panel.filter.clone());
        cx.update_window(handle, |_, window, cx| {
            let focus = filter.focus_handle(cx);
            window.focus(&focus, cx);
            window.render_frame(cx);
        })
        .unwrap();
        landed(cx);
        panel.read_with(cx, |panel, _| assert!(panel.inline_rename.is_none()));

        cx.update_window(handle, |_, window, cx| {
            panel.update(cx, |panel, cx| {
                assert!(panel.begin_inline_rename(root.join("a.txt"), window, cx));
            });
            window.render_frame(cx);
            window.input("typed", cx);
        })
        .unwrap();
        landed(cx);
        panel.read_with(cx, |panel, cx| {
            let open = panel.inline_rename.as_ref().unwrap();
            assert_eq!(open.path, root.join("a.txt"));
            assert_eq!(open.input.read(cx).value().as_ref(), "typed.txt");
        });
    }
}

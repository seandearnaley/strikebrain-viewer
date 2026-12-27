//! Shared drag-and-drop payload and ghost preview for outbound OS drags
//! (`STR-52`) and top-level Explorer folder reordering (`STR-53`).
//!
//! Payloads are built lazily when a drag actually starts (`preview`) or leaves
//! the window (`external_payload`), so rendering thousands of rows or checked
//! tiles performs zero path allocations or gallery scans.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use explorer::{Check, Explorer, HeldNode, NodeId, Tree};
use gpui_kit::assets::IconName as AssetIcon;
use gpui_kit::component::{ActiveTheme as _, Icon, ThemeStyled as _, h_flex};
use gpui_kit::{
    App, AppContext as _, Context, Entity, ExternalDragPayload, FileDragPaths, FontWeight, Global,
    InteractiveElement as _, IntoElement, ParentElement as _, Pixels, Point, Render, SharedString,
    Styled as _, Window, div, px,
};

use crate::explorer_panel::grouped;
use crate::state::AppState;

/// Records file paths emitted by outbound OS drags when a drag crosses out
/// of a window, so headless UI tests can verify outbound OS drags without
/// touching private GPUI test-platform internals.
#[derive(Default, Debug)]
pub struct ExternalDragProbe(Vec<(PathBuf, bool)>);

impl Global for ExternalDragProbe {}

impl ExternalDragProbe {
    /// Returns and clears the `(path, is_dir)` pairs emitted since the last call.
    pub fn take(&mut self) -> Vec<(PathBuf, bool)> {
        std::mem::take(&mut self.0)
    }
}

/// Lightweight handle attached via `on_drag` to draggable tree rows,
/// gallery/folder tiles, folder list rows, and Stage Search results.
#[derive(Clone, Debug)]
pub(crate) struct DraggedItems {
    state: Entity<AppState>,
    node: Option<HeldNode>,
    picked_from: Option<Arc<Tree>>,
    fallback_path: Option<PathBuf>,
    top_level_folder: bool,
}

impl DraggedItems {
    /// Builds an O(1) zero-allocation drag handle for a node in `AppState`.
    #[must_use]
    pub(crate) fn for_node(
        state: Entity<AppState>,
        tree: &Arc<Tree>,
        node: HeldNode,
        top_level_folder: bool,
    ) -> Self {
        Self {
            state,
            node: Some(node),
            picked_from: Some(Arc::clone(tree)),
            fallback_path: None,
            top_level_folder,
        }
    }

    pub(crate) fn reordered_folder(&self, state: &AppState) -> Option<HeldNode> {
        if !self.top_level_folder {
            return None;
        }
        let (explorer, id) = self.shown(state)?;
        Some(explorer.tree().hold(id))
    }

    pub(crate) const fn reorders(&self) -> bool {
        self.top_level_folder
    }

    pub(crate) const fn node(&self) -> Option<HeldNode> {
        self.node
    }

    pub(crate) fn can_drop_into_dir(
        &self,
        dest_id: NodeId<'_>,
        dest_dir: &Path,
        copy: bool,
        state: &AppState,
    ) -> bool {
        if let Some((explorer, id)) = self.shown(state) {
            let tree = explorer.tree();
            if carries_checked(explorer, id) {
                if state.has_standalone_files()
                    && explorer
                        .gallery()
                        .any(|file| state.is_folder_row(tree.hold(file)))
                {
                    return false;
                }
                return copy
                    || explorer
                        .gallery()
                        .any(|file| tree.parent(file) != Some(dest_id));
            }
            if state.is_folder_row(tree.hold(id)) {
                return false;
            }
            if std::iter::successors(Some(dest_id), |n| tree.parent(*n))
                .any(|ancestor| ancestor == id)
            {
                return false;
            }
            return copy || tree.parent(id) != Some(dest_id);
        }
        let Some(src) = self.fallback_path.as_deref() else {
            return false;
        };
        if !src.is_absolute()
            || state.is_top_level_path(src)
            || crate::file_ops::is_same_or_descendant(src, dest_dir)
        {
            return false;
        }
        copy || src.parent() != Some(dest_dir)
    }

    pub(crate) fn paths(&self, cx: &App) -> Vec<PathBuf> {
        self.entries(cx).into_iter().map(|(path, _)| path).collect()
    }

    /// Builds a drag handle for a Stage Search hit.
    #[must_use]
    pub(crate) fn for_search_hit(
        state: Entity<AppState>,
        path: PathBuf,
        node: Option<HeldNode>,
    ) -> Self {
        Self {
            state,
            node,
            picked_from: None,
            fallback_path: Some(path),
            top_level_folder: false,
        }
    }

    fn shown<'a>(&self, state: &'a AppState) -> Option<(&'a Explorer, NodeId<'a>)> {
        let (explorer, node) = (state.explorer()?, self.node?);
        let tree = explorer.tree();
        let id = tree.node(node).or_else(|| {
            let picked_from = self.picked_from.as_deref()?;
            tree.find_abs(&picked_from.abs_path(picked_from.node(node)?))
        })?;
        Some((explorer, id))
    }

    /// The `(path, is_dir)` list a drag out of the window carries.
    ///
    /// Dragging a checked item carries every checked file in display order,
    /// matching Finder's multi-selection drag semantics (`STR-52`). Dragging an
    /// unchecked item carries only that item.
    fn entries(&self, cx: &App) -> Vec<(PathBuf, bool)> {
        let mut entries: Vec<_> = match self.shown(self.state.read(cx)) {
            Some((explorer, id)) if carries_checked(explorer, id) => explorer
                .gallery()
                .map(|file| (explorer.tree().abs_path(file), false))
                .collect(),
            Some((explorer, id)) => {
                let tree = explorer.tree();
                vec![(tree.abs_path(id), tree.kind(id).is_folder())]
            }
            None => self.fallback_path.iter().cloned().zip([false]).collect(),
        };
        entries.retain(|(path, _)| path.is_absolute());
        entries
    }

    fn ghost(&self, cx: &App) -> DragGhost {
        let one = |label: String, is_folder| DragGhost {
            label: label.into(),
            is_folder,
            multi: false,
        };
        let Some((explorer, id)) = self.shown(self.state.read(cx)) else {
            let name = self.fallback_path.as_deref().map(file_name);
            return one(name.unwrap_or_default(), false);
        };
        let tree = explorer.tree();
        if !carries_checked(explorer, id) {
            return one(tree.name(id).to_owned(), tree.kind(id).is_folder());
        }
        match (explorer.gallery_len(), explorer.gallery().next()) {
            (1, Some(file)) => one(tree.name(file).to_owned(), false),
            (count, _) => DragGhost {
                label: format!("{} items", grouped(count)).into(),
                is_folder: false,
                multi: true,
            },
        }
    }
}

fn carries_checked(explorer: &Explorer, id: NodeId) -> bool {
    explorer.check(id) == Check::On && explorer.gallery_len() > 0
}

/// Compact floating pill rendered under the cursor during an in-window drag.
pub(crate) struct DragGhost {
    label: SharedString,
    is_folder: bool,
    multi: bool,
}

impl Render for DragGhost {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let icon = if self.multi {
            AssetIcon::Layers
        } else if self.is_folder {
            AssetIcon::Folder
        } else {
            AssetIcon::File
        };
        let icon_color = if self.is_folder {
            theme.info
        } else {
            theme.muted_foreground
        };
        h_flex()
            .id("drag-ghost")
            .px_2p5()
            .py_1()
            .gap_1p5()
            .max_w(px(220.))
            .items_center()
            .popover_style(cx)
            .rounded_full_style(cx)
            .child(
                Icon::new(icon)
                    .size_3p5()
                    .flex_shrink_0()
                    .text_color(icon_color),
            )
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.popover_foreground)
                    .child(self.label.clone()),
            )
    }
}

/// Constructor passed to `InteractiveElement::on_drag`.
pub(crate) fn preview(
    drag: &DraggedItems,
    _: Point<Pixels>,
    _: &mut Window,
    cx: &mut App,
) -> Entity<DragGhost> {
    let ghost = drag.ghost(cx);
    cx.new(|_| ghost)
}

/// Resolver passed to `InteractiveElement::external_drag_payload`.
pub(crate) fn external_payload(
    drag: &DraggedItems,
    _: &mut Window,
    cx: &mut App,
) -> Option<ExternalDragPayload> {
    let files = drag.entries(cx);
    if files.is_empty() {
        return None;
    }
    if cx.has_global::<ExternalDragProbe>() {
        cx.global_mut::<ExternalDragProbe>()
            .0
            .extend_from_slice(&files);
    }
    Some(ExternalDragPayload::Files(FileDragPaths::new(files)))
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .map_or_else(|| path.display().to_string(), str::to_owned)
}

#[cfg(test)]
mod tests {
    use gpui_kit::{AppContext as _, Context, TestAppContext};

    use super::DraggedItems;
    use crate::state::{AppState, Launch};

    fn folders(state: &AppState) -> Vec<String> {
        let tree = state.explorer().unwrap().tree();
        let name = |top| tree.name(top).to_owned();
        tree.folders().map(name).collect()
    }

    #[gpui_kit::test]
    fn the_ghost_names_what_the_drag_carries(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a.txt", "b.txt", "c.txt"] {
            std::fs::write(dir.path().join(name), name).unwrap();
        }
        let root = explorer::canonical(dir.path()).unwrap();
        let state = cx.new(|cx| AppState::new(Launch::Folders(vec![root.clone()]), cx));
        cx.run_until_parked();
        let node = |name: &str, cx: &mut TestAppContext| {
            state.read_with(cx, |state, _| {
                let tree = state.explorer().unwrap().tree();
                tree.hold(tree.find_abs(&root.join(name)).unwrap())
            })
        };
        let [first, second, third] = ["a.txt", "b.txt", "c.txt"].map(|name| node(name, cx));
        let carried = |dragged, cx: &mut TestAppContext| {
            let drag = state.read_with(cx, |shown, _| {
                let tree = shown.explorer().unwrap().tree();
                DraggedItems::for_node(state.clone(), tree, dragged, false)
            });
            cx.read(|cx| {
                let files = drag.entries(cx).into_iter();
                let names: Vec<_> = files
                    .map(|(path, _)| path.file_name().unwrap().to_owned())
                    .collect();
                (drag.ghost(cx).label, names)
            })
        };
        let check = |node, cx: &mut TestAppContext| {
            state.update(cx, |state, cx| state.toggle_check(node, cx));
        };
        check(first, cx);
        assert_eq!(carried(first, cx), ("a.txt".into(), vec!["a.txt".into()]));
        check(second, cx);
        let both = ("2 items".into(), vec!["a.txt".into(), "b.txt".into()]);
        assert_eq!(carried(second, cx), both);
        assert_eq!(carried(third, cx), ("c.txt".into(), vec!["c.txt".into()]));
    }

    #[gpui_kit::test]
    fn a_folder_dragged_while_its_tree_is_replaced_is_the_one_that_moves(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let roots = ["a", "b", "c"].map(|name| dir.path().join(name));
        for root in &roots {
            std::fs::create_dir(root).unwrap();
        }
        let state = cx.new(|cx| AppState::new(Launch::Folders(roots.to_vec()), cx));
        cx.run_until_parked();
        let drag = state.read_with(cx, |shown, _| {
            let tree = shown.explorer().unwrap().tree();
            let first = tree.hold(tree.folders().next().unwrap());
            DraggedItems::for_node(state.clone(), tree, first, true)
        });
        let drop_at = |slot: usize, state: &mut AppState, cx: &mut Context<AppState>| {
            state.move_folder(drag.reordered_folder(state).unwrap(), slot, cx)
        };
        assert!(state.update(cx, |state, cx| drop_at(3, state, cx)));
        assert_eq!(state.read_with(cx, |s, _| folders(s)), ["b", "c", "a"]);
        let again = state.update(cx, |state, cx| drop_at(3, state, cx));
        assert!(!again, "b now has the id a had");
        assert_eq!(state.read_with(cx, |s, _| folders(s)), ["b", "c", "a"]);
        assert!(state.update(cx, |state, cx| drop_at(0, state, cx)));
        assert_eq!(state.read_with(cx, |s, _| folders(s)), ["a", "b", "c"]);
    }
}

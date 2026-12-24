//! Shared drag-and-drop payload and ghost preview for outbound OS drags
//! (`STR-52`) and top-level Explorer folder reordering (`STR-53`).
//!
//! Payloads are built lazily when a drag actually starts (`preview`) or leaves
//! the window (`external_payload`), so rendering thousands of rows or checked
//! tiles performs zero path allocations or gallery scans.

use std::path::{Path, PathBuf};

use explorer::{Check, HeldNode, NodeId};
use gpui_kit::assets::IconName as AssetIcon;
use gpui_kit::component::{ActiveTheme as _, Icon, ThemeStyled as _, h_flex};
use gpui_kit::{
    App, AppContext as _, Context, Entity, ExternalDragPayload, FileDragPaths, FontWeight, Global,
    InteractiveElement as _, IntoElement, ParentElement as _, Pixels, Point, Render, SharedString,
    Styled as _, Window, div, px,
};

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
    fallback_path: Option<PathBuf>,
    top_level_folder: bool,
}

struct ResolvedDrag {
    entries: Vec<(PathBuf, bool)>,
    label: SharedString,
    is_folder: bool,
}

impl DraggedItems {
    /// Builds an O(1) zero-allocation drag handle for a node in `AppState`.
    #[must_use]
    pub(crate) fn for_node(
        state: Entity<AppState>,
        node: HeldNode,
        top_level_folder: bool,
    ) -> Self {
        Self {
            state,
            node: Some(node),
            fallback_path: None,
            top_level_folder,
        }
    }

    pub(crate) fn reordered_folder(&self, cx: &App) -> Option<NodeId> {
        let folder = self.node.filter(|_| self.top_level_folder)?;
        self.state.read(cx).explorer()?.tree().node(folder)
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
            fallback_path: Some(path),
            top_level_folder: false,
        }
    }

    /// Resolves the concrete `(path, is_dir)` list and ghost label on demand.
    ///
    /// Dragging a checked item carries every checked item in display order,
    /// matching Finder's multi-selection drag semantics (`STR-52`). Dragging an
    /// unchecked item carries only that item.
    fn resolve(&self, cx: &App) -> Option<ResolvedDrag> {
        let state = self.state.read(cx);
        if let (Some(node), Some(explorer)) = (self.node, state.explorer())
            && let Some(id) = explorer.tree().node(node)
        {
            let tree = explorer.tree();
            if explorer.check(id) == Check::On {
                let checked: Vec<(PathBuf, bool)> = explorer
                    .gallery()
                    .map(|checked_id| {
                        (tree.abs_path(checked_id), tree.kind(checked_id).is_folder())
                    })
                    .filter(|(p, _)| p.is_absolute())
                    .collect();
                if checked.len() > 1 {
                    let label: SharedString = format!("{} items", checked.len()).into();
                    return Some(ResolvedDrag {
                        entries: checked,
                        label,
                        is_folder: false,
                    });
                }
                if let [single] = checked.as_slice() {
                    let label: SharedString = file_name(&single.0).into();
                    let is_folder = single.1;
                    return Some(ResolvedDrag {
                        entries: checked,
                        label,
                        is_folder,
                    });
                }
            }

            let path = tree.abs_path(id);
            let is_folder = tree.kind(id).is_folder();
            let label: SharedString = tree.name(id).to_owned().into();
            let entries = if path.is_absolute() {
                vec![(path, is_folder)]
            } else {
                Vec::new()
            };
            if !entries.is_empty() || self.top_level_folder {
                return Some(ResolvedDrag {
                    entries,
                    label,
                    is_folder,
                });
            }
        }

        let path = self.fallback_path.as_ref().filter(|p| p.is_absolute())?;
        let label: SharedString = file_name(path).into();
        Some(ResolvedDrag {
            entries: vec![(path.clone(), false)],
            label,
            is_folder: false,
        })
    }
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
    let resolved = drag.resolve(cx);
    let (label, is_folder, multi) = match resolved {
        Some(resolved) => (
            resolved.label,
            resolved.is_folder,
            resolved.entries.len() > 1,
        ),
        None => (SharedString::default(), false, false),
    };
    cx.new(|_| DragGhost {
        label,
        is_folder,
        multi,
    })
}

/// Resolver passed to `InteractiveElement::external_drag_payload`.
pub(crate) fn external_payload(
    drag: &DraggedItems,
    _: &mut Window,
    cx: &mut App,
) -> Option<ExternalDragPayload> {
    let resolved = drag.resolve(cx)?;
    let files: Vec<(PathBuf, bool)> = resolved
        .entries
        .into_iter()
        .filter(|(path, _)| path.is_absolute())
        .collect();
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
    use gpui_kit::{AppContext as _, TestAppContext};

    use super::DraggedItems;
    use crate::state::{AppState, Launch};

    fn folders(state: &AppState) -> Vec<String> {
        let tree = state.explorer().unwrap().tree();
        let name = |top| tree.name(top).to_owned();
        tree.folders().map(name).collect()
    }

    #[gpui_kit::test]
    fn a_folder_dragged_while_its_tree_is_replaced_moves_nothing(cx: &mut TestAppContext) {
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
            DraggedItems::for_node(state.clone(), first, true)
        });
        let dragged = |cx: &mut TestAppContext| cx.update(|cx| drag.reordered_folder(cx));
        let first = dragged(cx).unwrap();
        assert!(state.update(cx, |state, cx| state.move_folder(first, 3, cx)));
        assert_eq!(state.read_with(cx, |s, _| folders(s)), ["b", "c", "a"]);
        assert_eq!(dragged(cx), None, "b now has the id a had");
    }
}

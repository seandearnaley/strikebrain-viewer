//! The open folder's immediate children in display order. Both layouts borrow
//! the engine's order directly unless a filter needs a subset of it.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use explorer::{
    Direction, Explorer, HeldNode, Kind, NodeId, Query, Sort, SortKey, Tree, format_size,
};
use gpui_kit::assets::IconName as Icons;
use gpui_kit::component::button::{Button, ButtonGroup, ButtonVariants as _};
use gpui_kit::component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::slider::{Slider, SliderState};
use gpui_kit::component::{ActiveTheme as _, Icon, Selectable as _, Sizable as _, h_flex};
use gpui_kit::{
    Anchor, App, ClickEvent, Entity, IntoElement, ParentElement as _, Role, Styled as _,
    TestSupportExt as _, Window, container_query, div, prelude::*, px,
};

use crate::columns::{self, Columns};
use crate::explorer_panel::grouped;
use crate::stage::grouping::ResultGrouping;
use crate::state::{AppState, FolderLayout, TileCrop};
use crate::theme::TABULAR_FIGURES;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Options {
    pub(super) sort: Sort,
    filter: u64,
    hidden: u64,
    sized: bool,
}

impl Options {
    pub(super) fn new(e: &Explorer, id: NodeId) -> Self {
        Self {
            sort: e.sort(),
            filter: e.visibility().stamp(),
            hidden: e.hidden_stamp(),
            sized: e.tree().size(id).is_some(),
        }
    }
}

pub(super) struct Folder {
    pub(super) node: HeldNode,
    path: PathBuf,
    filtered: Option<Vec<HeldNode>>,
    focus: Option<(usize, String)>,
}

impl Folder {
    pub(super) fn new(e: &Explorer, id: NodeId) -> Self {
        let filtered = (e.is_filter_active() || e.has_hidden()).then(|| {
            e.children(id)
                .iter()
                .filter(|&&child| e.visibility().is_visible(child) && !e.is_hidden(child))
                .map(|&child| e.tree().hold(child))
                .collect()
        });
        Self {
            node: e.tree().hold(id),
            path: e.tree().abs_path(id),
            filtered,
            focus: None,
        }
    }

    pub(super) fn is_current(&self, state: &AppState) -> bool {
        state.stage_view() == crate::StageView::Folder && state.current() == Some(self.node)
    }

    pub(super) fn entries<'a>(&'a self, e: &'a Explorer) -> Entries<'a> {
        match (e.tree().node(self.node), &self.filtered) {
            (None, _) => Entries::All(&[]),
            (Some(_), Some(shown)) => Entries::Filtered(e.tree(), shown),
            (Some(id), None) => Entries::All(e.children(id)),
        }
    }

    pub(super) fn empty_label(&self, e: &Explorer) -> &'static str {
        let tree = e.tree();
        let id = tree.node(self.node);
        if id.is_some_and(|id| tree.kind(id) == Kind::Unreadable) {
            "Folder unavailable"
        } else if id.is_some_and(|id| tree.is_partial(id)) {
            "Reading folder…"
        } else if e.is_filter_active() && id.is_some_and(|id| e.visible_child_count(id) > 0) {
            "No matching items"
        } else {
            "Empty folder"
        }
    }

    /// Recover the focused child by name, including when a rescan renumbers it.
    pub(super) fn carry_focus(&mut self, previous: &Self, e: &Explorer) -> bool {
        if self.path != previous.path {
            return false;
        }
        if let Some((prev_ix, name)) = &previous.focus {
            let entries = self.entries(e);
            let found = entries.from(0).position(|id| e.tree().name(id) == name);
            let len = entries.len();
            if let Some(ix) = found {
                self.focus = Some((ix, name.clone()));
            } else if e.has_hidden() && len > 0 {
                self.focus((*prev_ix).min(len - 1), e);
            } else {
                self.focus = None;
            }
        }
        true
    }

    pub(super) fn focused(&self) -> Option<usize> {
        self.focus.as_ref().map(|(ix, _)| *ix)
    }

    pub(super) fn focus(&mut self, ix: usize, e: &Explorer) {
        self.focus = self
            .entries(e)
            .get(ix)
            .map(|id| (ix, e.tree().name(id).to_owned()));
    }
}

#[derive(Clone, Copy)]
pub(super) enum Entries<'a> {
    All(&'a [NodeId<'a>]),
    Filtered(&'a Tree, &'a [HeldNode]),
}

impl<'a> Entries<'a> {
    pub(super) fn len(self) -> usize {
        match self {
            Self::All(ids) => ids.len(),
            Self::Filtered(_, shown) => shown.len(),
        }
    }

    pub(super) fn get(self, ix: usize) -> Option<NodeId<'a>> {
        match self {
            Self::All(ids) => ids.get(ix).copied(),
            Self::Filtered(tree, shown) => tree.node(*shown.get(ix)?),
        }
    }

    pub(super) fn from(self, start: usize) -> impl Iterator<Item = NodeId<'a>> {
        (start..self.len()).map_while(move |ix| self.get(ix))
    }

    pub(super) fn position(self, id: NodeId) -> Option<usize> {
        self.from(0).position(|entry| entry == id)
    }
}

pub(super) type GroupingSelectFn = Rc<dyn Fn(ResultGrouping, &mut App)>;

pub(super) struct GroupingControl {
    pub(super) active: ResultGrouping,
    pub(super) on_select: GroupingSelectFn,
}

pub(super) struct Toolbar {
    pub(super) sort: Sort,
    pub(super) crop: TileCrop,
    pub(super) count: usize,
    pub(super) count_override: Option<String>,
    pub(super) folder: Option<FolderToolbar>,
    pub(super) density: Option<Entity<SliderState>>,
    pub(super) grouping: Option<GroupingControl>,
    pub(super) state: Entity<AppState>,
}

#[derive(Clone, Copy)]
pub(super) struct FolderToolbar {
    pub(super) layout: FolderLayout,
    pub(super) total: usize,
    pub(super) filtered: bool,
    pub(super) follow: Option<bool>,
}

pub(super) fn toolbar(bar: Toolbar, cx: &App) -> impl IntoElement + use<> {
    let border = cx.theme().border.opacity(0.6);
    div()
        .id("stage-toolbar")
        .test_support()
        .h_9()
        .w_full()
        .flex_shrink_0()
        .border_b_1()
        .border_color(border)
        .child(container_query(move |size, _, cx| {
            toolbar_contents(bar, size.width, cx)
        }))
}

fn layout_switch(layout: FolderLayout, labels: bool) -> impl IntoElement + use<> {
    let items = [
        (
            "folder-gallery-view",
            "Gallery view",
            Icons::LayoutGrid,
            FolderLayout::Gallery,
        ),
        (
            "folder-list-view",
            "List view",
            Icons::List,
            FolderLayout::List,
        ),
        (
            "folder-storage-view",
            "Storage view",
            Icons::ChartPie,
            FolderLayout::Storage,
        ),
        (
            "folder-atlas-view",
            "Atlas view",
            Icons::Orbit,
            FolderLayout::Atlas,
        ),
    ];
    let mut group = ButtonGroup::new("folder-views").small().compact();
    for (id, label, icon, mode) in items {
        group = group.child(
            Button::new(id)
                .icon(icon)
                .when(labels, |button| {
                    button.label(match mode {
                        FolderLayout::Gallery => "Gallery",
                        FolderLayout::List => "List",
                        FolderLayout::Storage => "Storage",
                        FolderLayout::Atlas => "Atlas",
                    })
                })
                .accessibility_label(label)
                .tooltip(label)
                .selected(layout == mode)
                .on_click(move |_, window, cx| match mode {
                    FolderLayout::Gallery => {
                        window.dispatch_action(Box::new(crate::keys::FolderGalleryView), cx);
                    }
                    FolderLayout::List => {
                        window.dispatch_action(Box::new(crate::keys::FolderListView), cx);
                    }
                    FolderLayout::Storage => {
                        window.dispatch_action(Box::new(crate::keys::FolderStorageView), cx);
                    }
                    FolderLayout::Atlas => {
                        window.dispatch_action(Box::new(crate::keys::FolderAtlasView), cx);
                    }
                }),
        );
    }
    group
}

fn toolbar_count(count: usize, folder: Option<FolderToolbar>) -> String {
    if let Some(folder) = folder {
        if count != folder.total {
            format!("{} of {} items", grouped(count), grouped(folder.total))
        } else if count == 1 {
            "1 item".into()
        } else {
            format!("{} items", grouped(count))
        }
    } else if count == 1 {
        "1 selected".into()
    } else {
        format!("{} selected", grouped(count))
    }
}

fn grouping_button(ctrl: GroupingControl, cx: &App) -> impl IntoElement + use<> {
    let active = ctrl.active;
    let is_active = active != ResultGrouping::None;
    let theme = cx.theme();
    let on_select = ctrl.on_select;
    Button::new("gallery-grouping")
        .ghost()
        .small()
        .compact()
        .selected(is_active)
        .icon(
            Icon::new(Icons::Layers)
                .size_3p5()
                .text_color(if is_active {
                    theme.primary
                } else {
                    theme.muted_foreground
                }),
        )
        .label(active.label())
        .accessibility_label(format!("Grouping: {}", active.menu_label()))
        .tooltip("Group Tiles")
        .dropdown_menu_with_anchor(Anchor::TopRight, move |mut menu, _, _| {
            menu = menu.label("Group Tiles");
            for mode in ResultGrouping::ALL {
                let on_select = Rc::clone(&on_select);
                menu = menu.item(
                    PopupMenuItem::new(mode.menu_label())
                        .checked(active == mode)
                        .on_click(move |_, _, cx| on_select(mode, cx)),
                );
            }
            menu
        })
}

fn crop_button(crop: TileCrop, state: Entity<AppState>) -> impl IntoElement + use<> {
    let label = match crop {
        TileCrop::Fit => "Fit",
        TileCrop::Fill => "Fill",
    };
    Button::new("tile-crop")
        .ghost()
        .small()
        .compact()
        .label(label)
        .selected(crop == TileCrop::Fill)
        .accessibility_label(label)
        .on_click(move |_, _, cx| state.update(cx, AppState::toggle_tile_crop))
}

fn follow_button(following: bool, labels: bool, cx: &App) -> impl IntoElement + use<> {
    let icon_color = if following {
        cx.theme().primary
    } else {
        cx.theme().muted_foreground
    };
    Button::new("folder-follow")
        .ghost()
        .small()
        .compact()
        .icon(Icon::new(Icons::Radio).text_color(icon_color))
        .when(labels, |button| button.label("Follow"))
        .tooltip("Follow Folder")
        .accessibility_label("Follow Folder")
        .selected(following)
        .on_click(|_, window, cx| {
            window.dispatch_action(Box::new(crate::keys::ToggleFollowFolder), cx);
        })
}

fn toolbar_contents(bar: Toolbar, width: gpui_kit::Pixels, cx: &App) -> impl IntoElement + use<> {
    let Toolbar {
        sort,
        crop,
        count,
        count_override,
        folder,
        density,
        grouping,
        state,
    } = bar;
    let is_list = folder.is_some_and(|f| f.layout == FolderLayout::List);
    let is_storage = folder.is_some_and(|f| f.layout == FolderLayout::Storage);
    let is_atlas = folder.is_some_and(|f| f.layout == FolderLayout::Atlas);
    let hide_grid_tools = is_list || is_storage || is_atlas;
    let labels = width >= px(560.);
    let show_sort_label = if folder.is_some() {
        width >= px(560.)
    } else {
        width >= px(360.)
    };
    let slider_width = if width >= px(420.) {
        Some(px(88.))
    } else if width >= px(300.) {
        Some(px(64.))
    } else {
        None
    };

    h_flex()
        .w_full()
        .flex_shrink_0()
        .h_full()
        .items_center()
        .px_2()
        .gap_1()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_xs()
                .font_features(TABULAR_FIGURES.clone())
                .text_color(cx.theme().muted_foreground)
                .child(count_override.unwrap_or_else(|| toolbar_count(count, folder))),
        )
        .when_some(
            (!hide_grid_tools)
                .then_some(slider_width)
                .flatten()
                .zip(density),
            |row, (w, density)| {
                row.child(
                    div()
                        .id("tile-density")
                        .test_support()
                        .w(w)
                        .px_1()
                        .flex_shrink_0()
                        .child(
                            Slider::new(&density)
                                .horizontal()
                                .tab_stop(false)
                                .accessibility_label("Tile size"),
                        ),
                )
            },
        )
        .when(!hide_grid_tools, |row| {
            row.child(crop_button(crop, state.clone()))
        })
        .when_some(
            (!hide_grid_tools).then_some(grouping).flatten(),
            |row, ctrl| row.child(grouping_button(ctrl, cx)),
        )
        .when_some(folder, |row, folder| {
            let show_follow_label = width >= px(640.);
            row.when_some(folder.follow, |row, following| {
                row.child(follow_button(following, show_follow_label, cx))
            })
            .child(
                Button::new("folder-filter")
                    .ghost()
                    .small()
                    .icon(Icons::ListFilter)
                    .tooltip("Filter files")
                    .accessibility_label("Filter files")
                    .selected(folder.filtered)
                    .on_click(|_, window, cx| {
                        window.dispatch_action(Box::new(crate::keys::FocusFilter), cx);
                    }),
            )
        })
        .when(!is_storage && !is_atlas, |row| {
            row.child(sort_button(sort, show_sort_label, state))
        })
        .children(folder.map(|f| layout_switch(f.layout, labels)))
}

fn sort_label(sort: Sort) -> String {
    let key = match sort.key {
        SortKey::Name => "Name",
        SortKey::Type => "Type",
        SortKey::Size => "Size",
    };
    let arrow = match sort.direction {
        Direction::Ascending => "↑",
        Direction::Descending => "↓",
    };
    format!("{key} {arrow}")
}

fn sort_button(sort: Sort, show_label: bool, state: Entity<AppState>) -> impl IntoElement {
    Button::new("folder-sort")
        .small()
        .ghost()
        .icon(Icons::ArrowUpDown)
        .when(show_label, |btn| btn.label(sort_label(sort)))
        .tooltip("Sort by")
        .accessibility_label("Sort by")
        .dropdown_menu_with_anchor(Anchor::TopRight, move |mut menu, _, _| {
            let item = |label, next: Sort, checked| {
                let state = state.clone();
                PopupMenuItem::new(label)
                    .checked(checked)
                    .on_click(move |_, _, cx| state.update(cx, |s, cx| s.set_sort(next, cx)))
            };
            for (key, label) in [
                (SortKey::Name, "Name"),
                (SortKey::Type, "Type"),
                (SortKey::Size, "Size"),
            ] {
                menu = menu.item(item(label, Sort { key, ..sort }, sort.key == key));
            }
            menu = menu.separator();
            for (direction, label) in [
                (Direction::Ascending, "Ascending"),
                (Direction::Descending, "Descending"),
            ] {
                menu = menu.item(item(
                    label,
                    Sort { direction, ..sort },
                    sort.direction == direction,
                ));
            }
            menu
        })
}

#[derive(Clone, Copy)]
pub(super) struct DetailsRow<'a> {
    pub(super) id: NodeId<'a>,
    pub(super) columns: Columns,
    pub(super) focused: bool,
}

pub(super) fn details_row<F: Fn(&ClickEvent, &mut Window, &mut App) + 'static>(
    e: &Explorer,
    state: &Entity<AppState>,
    row: DetailsRow<'_>,
    open: F,
    cx: &App,
) -> impl IntoElement + use<F> {
    let DetailsRow {
        id,
        columns,
        focused,
    } = row;
    let tree = e.tree();
    let node = tree.hold(id);
    let menu_state = state.clone();
    let name = tree.name(id).to_owned();
    let ext = tree.extension(id);
    let (icon, kind) = match tree.kind(id) {
        Kind::Dir | Kind::Unreadable => (
            Icon::new(Icons::Folder).text_color(cx.theme().info),
            "Folder",
        ),
        Kind::Symlink => (Icon::new(Icons::FileSymlink), "Link"),
        Kind::File => (
            Icon::new(crate::row::file_icon(ext)),
            if ext.is_empty() { "File" } else { ext },
        ),
    };
    let muted = cx.theme().muted_foreground;
    let hover = cx.theme().muted;
    let drag = (tree.is_joined() || tree.root_path().is_absolute())
        .then(|| crate::drag::DraggedItems::for_node(state.clone(), tree, node, false));
    let is_cut = state.read(cx).is_path_cut(&tree.abs_path(id));
    columns::line()
        .id(("folder-entry", id.index()))
        .test_support()
        .role(Role::ListItem)
        .aria_selected(focused)
        .aria_label(name.clone())
        .h_8()
        .text_sm()
        .cursor_pointer()
        .hover(move |s| s.bg(hover))
        .when(focused, |row| row.bg(cx.theme().accent))
        .when(is_cut, |row| row.opacity(0.45))
        .child(
            h_flex()
                .min_w_0()
                .flex_1()
                .gap_2()
                .child(icon.size_4().flex_shrink_0())
                .child(div().truncate().child(name)),
        )
        .when(columns.extension, |row| {
            row.child(
                columns::extension_cell()
                    .text_xs()
                    .text_color(muted)
                    .child(kind.to_owned()),
            )
        })
        .when(columns.size, |row| {
            row.child(
                columns::size_cell()
                    .text_xs()
                    .text_color(muted)
                    .font_features(TABULAR_FIGURES.clone())
                    .child(
                        tree.display_size(id)
                            .map_or_else(|| "—".into(), format_size),
                    ),
            )
        })
        .on_click(open)
        .when_some(drag, |row, drag| {
            row.on_drag(drag, crate::drag::preview)
                .external_drag_payload(crate::drag::external_payload)
        })
        .context_menu(move |menu, _, cx| {
            crate::context_menu::build_node_menu(
                menu,
                &menu_state,
                node,
                crate::context_menu::IndexMenuActions::default(),
                cx,
            )
        })
}

/// Whether the sidebar's filter would show the file at `path`, by its name
/// and those of the folders above it up to its open folder, for a view whose
/// files are not the tree's.
pub(super) fn names_pass(query: &Query, roots: &[PathBuf], path: &Path) -> bool {
    if query.is_empty() {
        return true;
    }
    let root = roots
        .iter()
        .filter(|root| path.starts_with(root))
        .max_by_key(|root| root.as_os_str().len());
    let above = root.and_then(|root| root.parent()).unwrap_or(Path::new(""));
    let names = path.strip_prefix(above).unwrap_or(path);
    query.matches_names(names.iter().map(OsStr::to_string_lossy))
}

#[cfg(test)]
mod tests {
    use super::{FolderLayout, FolderToolbar, toolbar_count};

    #[test]
    fn the_toolbar_groups_its_counts() {
        let folder = |total| {
            Some(FolderToolbar {
                layout: FolderLayout::List,
                total,
                filtered: false,
                follow: Some(false),
            })
        };
        assert_eq!(toolbar_count(1, None), "1 selected");
        assert_eq!(toolbar_count(1_000, None), "1,000 selected");
        assert_eq!(toolbar_count(1_000, folder(1_000)), "1,000 items");
        assert_eq!(toolbar_count(1_000, folder(2_000)), "1,000 of 2,000 items");
    }
}

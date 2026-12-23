//! Shared right-click context menus across sidebar tree rows, Stage folder
//! entries, gallery tiles, and content-search results.

use std::path::PathBuf;
use std::rc::Rc;

use explorer::{Check, Kind, NodeId};
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::{App, ClipboardItem, Entity};

use crate::menus::REVEAL;
use crate::state::AppState;

/// What an item does when chosen, for the menu's owner to say: "Re-index
/// Folder", or "Open" where the row is not one of the tree's.
pub(crate) type MenuHandler = Rc<dyn Fn(&mut App)>;

/// Builds the context menu for a tree node (file, subfolder, or top-level
/// sidebar row), respecting active multi-selection when triggered on a checked
/// item.
pub(crate) fn build_node_menu(
    mut menu: PopupMenu,
    state: &Entity<AppState>,
    generation: u64,
    id: NodeId,
    on_reindex: Option<MenuHandler>,
    cx: &App,
) -> PopupMenu {
    let model = state.read(cx);
    if model.staged().0 != generation {
        return menu;
    }
    let Some(explorer) = model.explorer() else {
        return menu;
    };
    let tree = explorer.tree();
    let kind = tree.kind(id);
    let path = tree.abs_path(id);
    let on_disk = path.is_absolute();
    let is_top_level = model.is_folder_row(id);
    let check = explorer.check(id);
    let selected_count = model.selected_count();
    let multi_count = (selected_count > 1 && check == Check::On).then_some(selected_count);

    if tree.is_file(id) {
        let open_path = path.clone();
        let similar_path = path.clone();
        let similar_state = state.clone();
        menu = menu
            .item(
                PopupMenuItem::new("Open in Default App")
                    .disabled(!on_disk)
                    .on_click(move |_, _, cx| cx.open_with_system(&open_path)),
            )
            .item(
                PopupMenuItem::new("Find Similar")
                    .disabled(!on_disk)
                    .on_click(move |_, _, cx| {
                        similar_state.update(cx, |s, cx| s.find_similar(similar_path.clone(), cx));
                    }),
            );
    }

    let reveal_path = path.clone();
    menu = menu.item(
        PopupMenuItem::new(REVEAL)
            .disabled(!on_disk)
            .on_click(move |_, _, cx| cx.reveal_path(&reveal_path)),
    );
    menu = add_copy_item(menu, state, path, multi_count);
    menu = add_selection_item(
        menu,
        state,
        generation,
        id,
        multi_count
            .is_none()
            .then_some((check, explorer.can_check(id))),
    );

    if kind == Kind::Dir {
        menu = add_subtree_items(menu, state, generation, id);
    }

    if let Some(reindex) = on_reindex {
        menu = menu
            .separator()
            .item(PopupMenuItem::new("Re-index Folder").on_click(move |_, _, cx| reindex(cx)));
    }

    if is_top_level {
        let state = state.clone();
        menu = menu
            .separator()
            .item(
                PopupMenuItem::new("Remove from Sidebar").on_click(move |_, _, cx| {
                    state.update(cx, |s, cx| s.remove_folder_checked(generation, id, cx));
                }),
            );
    }

    menu
}

fn add_copy_item(
    menu: PopupMenu,
    state: &Entity<AppState>,
    path: PathBuf,
    multi_count: Option<usize>,
) -> PopupMenu {
    if let Some(count) = multi_count {
        let state = state.clone();
        menu.item(
            PopupMenuItem::new(format!("Copy {count} Paths")).on_click(move |_, _, cx| {
                let text = state
                    .read(cx)
                    .selected_paths()
                    .into_iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("\n");
                if !text.is_empty() {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
            }),
        )
    } else {
        menu.item(PopupMenuItem::new("Copy Path").on_click(move |_, _, cx| {
            let text = path.to_string_lossy().into_owned();
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }))
    }
}

fn add_selection_item(
    menu: PopupMenu,
    state: &Entity<AppState>,
    generation: u64,
    id: NodeId,
    single: Option<(Check, bool)>,
) -> PopupMenu {
    let menu = menu.separator();
    let state = state.clone();
    match single {
        None => menu.item(
            PopupMenuItem::new("Deselect All")
                .on_click(move |_, _, cx| state.update(cx, AppState::clear_selection)),
        ),
        Some((check, can_check)) => {
            let label = if check == Check::On {
                "Deselect"
            } else {
                "Select"
            };
            menu.item(
                PopupMenuItem::new(label)
                    .disabled(!can_check)
                    .on_click(move |_, _, cx| {
                        state.update(cx, |s, cx| s.toggle_check_node(generation, id, cx));
                    }),
            )
        }
    }
}

fn add_subtree_items(
    menu: PopupMenu,
    state: &Entity<AppState>,
    generation: u64,
    id: NodeId,
) -> PopupMenu {
    let expand_state = state.clone();
    let collapse_state = state.clone();
    menu.separator()
        .item(
            PopupMenuItem::new("Expand Subtree").on_click(move |_, _, cx| {
                expand_state.update(cx, |s, cx| s.expand_subtree(generation, id, cx));
            }),
        )
        .item(
            PopupMenuItem::new("Collapse Subtree").on_click(move |_, _, cx| {
                collapse_state.update(cx, |s, cx| s.collapse_subtree(generation, id, cx));
            }),
        )
}

/// Builds a file-level context menu for a standalone path on disk (such as a
/// content-search result).
pub(crate) fn build_path_menu(
    menu: PopupMenu,
    state: &Entity<AppState>,
    path: PathBuf,
) -> PopupMenu {
    let on_disk = path.is_absolute();
    let open_path = path.clone();
    let similar_path = path.clone();
    let similar_state = state.clone();
    let reveal_path = path.clone();
    menu.item(
        PopupMenuItem::new("Open in Default App")
            .disabled(!on_disk)
            .on_click(move |_, _, cx| cx.open_with_system(&open_path)),
    )
    .item(
        PopupMenuItem::new("Find Similar")
            .disabled(!on_disk)
            .on_click(move |_, _, cx| {
                similar_state.update(cx, |s, cx| s.find_similar(similar_path.clone(), cx));
            }),
    )
    .item(
        PopupMenuItem::new(REVEAL)
            .disabled(!on_disk)
            .on_click(move |_, _, cx| cx.reveal_path(&reveal_path)),
    )
    .item(PopupMenuItem::new("Copy Path").on_click(move |_, _, cx| {
        let text = path.to_string_lossy().into_owned();
        cx.write_to_clipboard(ClipboardItem::new_string(text));
    }))
}

/// Builds the context menu for an entry in the Storage view (treemap tile,
/// breakdown row, top-file row, or breadcrumb folder).
pub(crate) fn build_storage_menu(
    mut menu: PopupMenu,
    state: &Entity<AppState>,
    kind: explorer::StorageKind,
    path: PathBuf,
    on_open: Option<MenuHandler>,
) -> PopupMenu {
    let on_disk = path.is_absolute();
    if let Some(open) = on_open {
        let label = if kind == explorer::StorageKind::Dir {
            "Open Folder"
        } else {
            "Open in Viewer"
        };
        menu = menu
            .item(PopupMenuItem::new(label).on_click(move |_, _, cx| open(cx)))
            .separator();
    }
    if matches!(
        kind,
        explorer::StorageKind::Dir | explorer::StorageKind::File
    ) {
        let open_path = path.clone();
        menu = menu.item(
            PopupMenuItem::new("Open in Default App")
                .disabled(!on_disk)
                .on_click(move |_, _, cx| cx.open_with_system(&open_path)),
        );
    }
    if kind == explorer::StorageKind::File {
        let similar_path = path.clone();
        let similar_state = state.clone();
        menu = menu.item(
            PopupMenuItem::new("Find Similar")
                .disabled(!on_disk)
                .on_click(move |_, _, cx| {
                    similar_state.update(cx, |s, cx| s.find_similar(similar_path.clone(), cx));
                }),
        );
    }
    let reveal_path = path.clone();
    menu.item(
        PopupMenuItem::new(REVEAL)
            .disabled(!on_disk)
            .on_click(move |_, _, cx| cx.reveal_path(&reveal_path)),
    )
    .item(PopupMenuItem::new("Copy Path").on_click(move |_, _, cx| {
        let text = path.to_string_lossy().into_owned();
        cx.write_to_clipboard(ClipboardItem::new_string(text));
    }))
}

/// Builds the context menu for an extension row in the Storage Extensions tab.
pub(crate) fn build_storage_extension_menu(
    mut menu: PopupMenu,
    state: &Entity<AppState>,
    ext: &str,
) -> PopupMenu {
    let label = if ext.is_empty() {
        "(no ext)".to_owned()
    } else {
        format!(".{ext}")
    };
    if !ext.is_empty() {
        let query = label.clone();
        let filter_state = state.clone();
        menu = menu.item(PopupMenuItem::new(format!("Filter by {label}")).on_click(
            move |_, _, cx| {
                filter_state.update(cx, |s, cx| s.set_query_external(&query, cx));
            },
        ));
    }
    menu.item(
        PopupMenuItem::new("Copy Extension").on_click(move |_, _, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(label.clone()));
        }),
    )
}

//! Shared right-click context menus across sidebar tree rows, Stage folder
//! entries, gallery tiles, and content-search results.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use explorer::{Check, HeldNode, Kind};
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{App, ClipboardEntry, ClipboardItem, Entity};

use crate::explorer_panel::grouped;
use crate::menus::REVEAL;
use crate::state::{AppState, FileOpRequest};

/// What an item does when chosen, for the menu's owner to say: "Re-index
/// Folder", or "Open" where the row is not one of the tree's.
pub(crate) type MenuHandler = Rc<dyn Fn(&mut App)>;

#[derive(Default)]
pub(crate) struct IndexMenuActions {
    pub(crate) reindex: Option<MenuHandler>,
    pub(crate) toggle_exclude: Option<(String, MenuHandler)>,
}

pub(crate) fn build_explorer_menu(
    menu: PopupMenu,
    state: &Entity<AppState>,
    cx: &App,
) -> PopupMenu {
    let model = state.read(cx);
    let open = !model.is_empty();
    let has_tree = model.explorer().is_some();
    let partial = model
        .explorer()
        .is_some_and(|e| e.tree().folders().any(|top| e.tree().is_partial(top)));
    let expand = if partial {
        "Expand Listed Folders"
    } else {
        "Expand All"
    };
    let shows_ignored = model.shows_ignored();

    menu.menu("Add Folder…", Box::new(crate::keys::AddFolder))
        .when(open, |menu| {
            menu.separator()
                .menu_with_disabled(expand, Box::new(crate::keys::ExpandAll), !has_tree)
                .menu_with_disabled(
                    "Collapse All",
                    Box::new(crate::keys::CollapseAll),
                    !has_tree,
                )
                .separator()
                .menu_with_check(
                    "Show Ignored",
                    shows_ignored,
                    Box::new(crate::keys::ToggleShowIgnored),
                )
                .menu("Refresh", Box::new(crate::keys::Refresh))
        })
}

/// Builds the context menu for a tree node (file, subfolder, or top-level
/// sidebar row), respecting active multi-selection when triggered on a checked
/// item.
pub(crate) fn build_node_menu(
    mut menu: PopupMenu,
    state: &Entity<AppState>,
    node: HeldNode,
    index_actions: IndexMenuActions,
    cx: &App,
) -> PopupMenu {
    let model = state.read(cx);
    let Some(explorer) = model.explorer() else {
        return menu;
    };
    let tree = explorer.tree();
    let Some(id) = tree.node(node) else {
        return menu;
    };
    let kind = tree.kind(id);
    let path = tree.abs_path(id);
    let on_disk = path.is_absolute();
    let is_top_level = model.is_folder_row(node);
    let check = explorer.check(id);
    let selected_count = model.selected_count();
    let multi_count = (selected_count > 1 && check == Check::On).then_some(selected_count);
    let has_clipboard = has_file_clipboard(model, cx);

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
    menu = add_copy_item(menu, state, path.clone(), multi_count);
    menu = add_file_op_items(
        menu,
        state,
        &NodeMenuTarget {
            path: &path,
            kind,
            on_disk,
            is_top_level,
            multi_count,
            has_clipboard,
        },
    );
    menu = add_selection_item(
        menu,
        state,
        node,
        multi_count
            .is_none()
            .then_some((check, explorer.can_check(id))),
    );

    if kind == Kind::Dir {
        menu = add_subtree_items(menu, state, node);
    }

    if index_actions.reindex.is_some() || index_actions.toggle_exclude.is_some() {
        menu = menu.separator();
        if let Some(reindex) = index_actions.reindex {
            menu = menu
                .item(PopupMenuItem::new("Re-index Folder").on_click(move |_, _, cx| reindex(cx)));
        }
        if let Some((label, toggle)) = index_actions.toggle_exclude {
            menu = menu.item(PopupMenuItem::new(label).on_click(move |_, _, cx| toggle(cx)));
        }
    }

    if is_top_level {
        let state = state.clone();
        menu = menu
            .separator()
            .item(
                PopupMenuItem::new("Remove from Sidebar").on_click(move |_, _, cx| {
                    state.update(cx, |s, cx| s.remove_folder(node, cx));
                }),
            );
    } else if on_disk {
        menu = add_trash_item(menu, state, path, multi_count);
    }

    menu
}

fn has_file_clipboard(model: &AppState, cx: &App) -> bool {
    if model.file_clipboard().is_some_and(|clip| !clip.is_empty()) {
        return true;
    }
    cx.read_from_clipboard().is_some_and(|item| {
        item.entries().iter().any(
            |entry| matches!(entry, ClipboardEntry::ExternalPaths(ext) if !ext.paths().is_empty()),
        )
    })
}

fn target_paths(
    state: &Entity<AppState>,
    path: &Path,
    multi_count: Option<usize>,
    cx: &App,
) -> Vec<PathBuf> {
    if multi_count.is_some() {
        state.read(cx).selected_paths()
    } else {
        vec![path.to_path_buf()]
    }
}

struct NodeMenuTarget<'a> {
    path: &'a Path,
    kind: Kind,
    on_disk: bool,
    is_top_level: bool,
    multi_count: Option<usize>,
    has_clipboard: bool,
}

fn add_file_op_items(
    mut menu: PopupMenu,
    state: &Entity<AppState>,
    target: &NodeMenuTarget<'_>,
) -> PopupMenu {
    if !target.on_disk {
        return menu;
    }
    let multi_count = target.multi_count;
    menu = menu.separator();
    if !target.is_top_level {
        let cut_state = state.clone();
        let cut_path = target.path.to_path_buf();
        let label = multi_count.map_or_else(
            || "Cut".to_owned(),
            |count| format!("Cut {} Items", grouped(count)),
        );
        menu = menu.item(PopupMenuItem::new(label).on_click(move |_, _, cx| {
            let paths = target_paths(&cut_state, &cut_path, multi_count, cx);
            cut_state.update(cx, |_, cx| {
                AppState::request_file_op(FileOpRequest::Cut(paths), cx);
            });
        }));
    }
    {
        let copy_state = state.clone();
        let copy_path = target.path.to_path_buf();
        let label = multi_count.map_or_else(
            || "Copy".to_owned(),
            |count| format!("Copy {} Items", grouped(count)),
        );
        menu = menu.item(PopupMenuItem::new(label).on_click(move |_, _, cx| {
            let paths = target_paths(&copy_state, &copy_path, multi_count, cx);
            copy_state.update(cx, |_, cx| {
                AppState::request_file_op(FileOpRequest::Copy(paths), cx);
            });
        }));
    }
    if target.has_clipboard
        && (!target.is_top_level || target.kind == Kind::Dir)
        && let Some(dest) = paste_target_dir(target.path, target.kind == Kind::Dir)
    {
        let paste_state = state.clone();
        let paste_dest = dest.clone();
        menu = menu.item(PopupMenuItem::new("Paste").on_click(move |_, _, cx| {
            paste_state.update(cx, |_, cx| {
                AppState::request_file_op(
                    FileOpRequest::Paste {
                        dest_dir: paste_dest.clone(),
                        force_move: false,
                    },
                    cx,
                );
            });
        }));
        if cfg!(target_os = "macos") {
            let move_state = state.clone();
            menu = menu.item(
                PopupMenuItem::new("Move Item Here").on_click(move |_, _, cx| {
                    move_state.update(cx, |_, cx| {
                        AppState::request_file_op(
                            FileOpRequest::Paste {
                                dest_dir: dest.clone(),
                                force_move: true,
                            },
                            cx,
                        );
                    });
                }),
            );
        }
    }
    if !target.is_top_level {
        if let Some(count) = multi_count
            && count >= 2
        {
            let label = format!("Compare {} Items", grouped(count));
            menu = menu.item(PopupMenuItem::new(label).on_click(|_, window, cx| {
                window.dispatch_action(
                    gpui_kit::Action::boxed_clone(&crate::keys::CompareSelected),
                    cx,
                );
            }));
        }
        menu = add_move_to_item(menu, state, target.path, multi_count);
    }
    if multi_count.is_none() && !target.is_top_level {
        let rename_state = state.clone();
        let rename_path = target.path.to_path_buf();
        menu = menu.item(PopupMenuItem::new("Rename…").on_click(move |_, _, cx| {
            rename_state.update(cx, |_, cx| {
                AppState::request_file_op(FileOpRequest::Rename(rename_path.clone()), cx);
            });
        }));
    }
    if target.kind == Kind::Dir && multi_count.is_none() {
        let folder_state = state.clone();
        let folder_parent = target.path.to_path_buf();
        menu = menu.item(PopupMenuItem::new("New Folder").on_click(move |_, _, cx| {
            folder_state.update(cx, |_, cx| {
                AppState::request_file_op(FileOpRequest::NewFolder(folder_parent.clone()), cx);
            });
        }));
    }
    menu
}

fn add_move_to_item(
    menu: PopupMenu,
    state: &Entity<AppState>,
    path: &Path,
    multi_count: Option<usize>,
) -> PopupMenu {
    let move_to_state = state.clone();
    let move_to_path = path.to_path_buf();
    let label = multi_count.map_or_else(
        || "Move to…".to_owned(),
        |count| format!("Move {} Items to…", grouped(count)),
    );
    menu.item(PopupMenuItem::new(label).on_click(move |_, _, cx| {
        let paths = target_paths(&move_to_state, &move_to_path, multi_count, cx);
        move_to_state.update(cx, |s, cx| {
            let safe: Vec<PathBuf> = paths
                .into_iter()
                .filter(|p| !s.is_top_level_path(p))
                .collect();
            if !safe.is_empty() {
                AppState::request_file_op(FileOpRequest::MoveTo(safe), cx);
            }
        });
    }))
}

fn paste_target_dir(path: &Path, is_dir: bool) -> Option<PathBuf> {
    if is_dir {
        Some(path.to_path_buf())
    } else {
        path.parent().map(Path::to_path_buf)
    }
}

fn add_trash_item(
    menu: PopupMenu,
    state: &Entity<AppState>,
    path: PathBuf,
    multi_count: Option<usize>,
) -> PopupMenu {
    let label = multi_count.map_or_else(
        || "Move to Trash".to_owned(),
        |count| format!("Move {} Items to Trash", grouped(count)),
    );
    let trash_state = state.clone();
    menu.separator().item(
        PopupMenuItem::new(label)
            .danger()
            .on_click(move |_, _, cx| {
                let paths = target_paths(&trash_state, &path, multi_count, cx);
                trash_state.update(cx, |s, cx| {
                    let safe: Vec<PathBuf> = paths
                        .into_iter()
                        .filter(|p| !s.is_top_level_path(p))
                        .collect();
                    if !safe.is_empty() {
                        AppState::request_file_op(FileOpRequest::Trash(safe), cx);
                    }
                });
            }),
    )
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
            PopupMenuItem::new(format!("Copy {} Paths", grouped(count))).on_click(
                move |_, _, cx| {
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
                },
            ),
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
    node: HeldNode,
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
                        state.update(cx, |s, cx| s.toggle_check(node, cx));
                    }),
            )
        }
    }
}

fn add_subtree_items(menu: PopupMenu, state: &Entity<AppState>, node: HeldNode) -> PopupMenu {
    let expand_state = state.clone();
    let collapse_state = state.clone();
    menu.separator()
        .item(
            PopupMenuItem::new("Expand Subtree").on_click(move |_, _, cx| {
                expand_state.update(cx, |s, cx| s.expand_subtree(node, cx));
            }),
        )
        .item(
            PopupMenuItem::new("Collapse Subtree").on_click(move |_, _, cx| {
                collapse_state.update(cx, |s, cx| s.collapse_subtree(node, cx));
            }),
        )
}

/// Builds a file-level context menu for a standalone path on disk (such as a
/// content-search result).
pub(crate) fn build_path_menu(
    menu: PopupMenu,
    state: &Entity<AppState>,
    path: PathBuf,
    cx: &App,
) -> PopupMenu {
    let on_disk = path.is_absolute();
    let is_top_level = state.read(cx).is_top_level_path(&path);
    let open_path = path.clone();
    let similar_path = path.clone();
    let similar_state = state.clone();
    let reveal_path = path.clone();
    let copy_path = path.clone();
    let mut menu = menu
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
        )
        .item(
            PopupMenuItem::new(REVEAL)
                .disabled(!on_disk)
                .on_click(move |_, _, cx| cx.reveal_path(&reveal_path)),
        )
        .item(PopupMenuItem::new("Copy Path").on_click(move |_, _, cx| {
            let text = copy_path.to_string_lossy().into_owned();
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }));
    if on_disk {
        let copy_state = state.clone();
        let cp_path = path.clone();
        menu = menu
            .separator()
            .item(PopupMenuItem::new("Copy").on_click(move |_, _, cx| {
                copy_state.update(cx, |_, cx| {
                    AppState::request_file_op(FileOpRequest::Copy(vec![cp_path.clone()]), cx);
                });
            }));
        if !is_top_level {
            let cut_state = state.clone();
            let cut_path = path.clone();
            let move_state = state.clone();
            let mv_path = path.clone();
            let rename_state = state.clone();
            let rn_path = path.clone();
            menu = menu
                .item(PopupMenuItem::new("Cut").on_click(move |_, _, cx| {
                    cut_state.update(cx, |_, cx| {
                        AppState::request_file_op(FileOpRequest::Cut(vec![cut_path.clone()]), cx);
                    });
                }))
                .item(PopupMenuItem::new("Move to…").on_click(move |_, _, cx| {
                    move_state.update(cx, |_, cx| {
                        AppState::request_file_op(FileOpRequest::MoveTo(vec![mv_path.clone()]), cx);
                    });
                }))
                .item(PopupMenuItem::new("Rename…").on_click(move |_, _, cx| {
                    rename_state.update(cx, |_, cx| {
                        AppState::request_file_op(FileOpRequest::Rename(rn_path.clone()), cx);
                    });
                }));
            menu = add_trash_item(menu, state, path, None);
        }
    }
    menu
}

/// Builds the context menu for an entry in the Storage view (treemap tile,
/// breakdown row, top-file row, or breadcrumb folder).
pub(crate) fn build_storage_menu(
    mut menu: PopupMenu,
    state: &Entity<AppState>,
    kind: explorer::StorageKind,
    path: PathBuf,
    on_open: Option<MenuHandler>,
    cx: &App,
) -> PopupMenu {
    let on_disk = path.is_absolute();
    let is_top_level = state.read(cx).is_top_level_path(&path);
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
    let copy_path = path.clone();
    menu = menu
        .item(
            PopupMenuItem::new(REVEAL)
                .disabled(!on_disk)
                .on_click(move |_, _, cx| cx.reveal_path(&reveal_path)),
        )
        .item(PopupMenuItem::new("Copy Path").on_click(move |_, _, cx| {
            let text = copy_path.to_string_lossy().into_owned();
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }));
    if on_disk {
        let copy_state = state.clone();
        let cp_path = path.clone();
        menu = menu
            .separator()
            .item(PopupMenuItem::new("Copy").on_click(move |_, _, cx| {
                copy_state.update(cx, |_, cx| {
                    AppState::request_file_op(FileOpRequest::Copy(vec![cp_path.clone()]), cx);
                });
            }));
        if !is_top_level {
            let cut_state = state.clone();
            let cut_path = path.clone();
            let move_state = state.clone();
            let mv_path = path.clone();
            let rename_state = state.clone();
            let rn_path = path.clone();
            menu = menu
                .item(PopupMenuItem::new("Cut").on_click(move |_, _, cx| {
                    cut_state.update(cx, |s, cx| {
                        if !s.is_top_level_path(&cut_path) {
                            AppState::request_file_op(
                                FileOpRequest::Cut(vec![cut_path.clone()]),
                                cx,
                            );
                        }
                    });
                }))
                .item(PopupMenuItem::new("Move to…").on_click(move |_, _, cx| {
                    move_state.update(cx, |s, cx| {
                        if !s.is_top_level_path(&mv_path) {
                            AppState::request_file_op(
                                FileOpRequest::MoveTo(vec![mv_path.clone()]),
                                cx,
                            );
                        }
                    });
                }))
                .item(PopupMenuItem::new("Rename…").on_click(move |_, _, cx| {
                    rename_state.update(cx, |s, cx| {
                        if !s.is_top_level_path(&rn_path) {
                            AppState::request_file_op(FileOpRequest::Rename(rn_path.clone()), cx);
                        }
                    });
                }));
            menu = add_trash_item(menu, state, path, None);
        }
    }
    menu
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

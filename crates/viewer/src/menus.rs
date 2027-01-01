//! The menu bar: the application menu, File, Edit, View, Go and Window, each
//! item an action the app handles, and About's handler. Items whose action
//! nothing on the focused path handles show disabled, as macOS asks GPUI before it
//! draws a menu: Check for Updates… and Check Automatically while the
//! window has no updater.
//!
//! macOS adds Enter Full Screen to the View menu itself, so the menu has
//! no item for `ToggleFullScreen`, only its key.
//!
//! An item's shortcut is the first key bound to its action. That is why
//! the View menu's Present is its own unbound action: `Present` is Space,
//! and a menu shortcut of Space would take the key from the filter input.

use gpui_kit::component::input::{Copy, Cut, Paste, Redo, SelectAll, Undo};
use gpui_kit::{App, Global, Menu, MenuItem, OsAction, PromptLevel, SystemMenuType, Window};

use crate::keys::{
    About, AddFolder, AppearanceDark, AppearanceLight, AppearanceSystem, CheckForUpdates,
    CloseWindow, CompareSelected, CopyPath, FindInFile, FocusSidebarFilter, FolderAtlasView,
    FolderGalleryView, FolderListView, FolderStorageView, GoBack, GoForward, Hide, HideOthers,
    Minimize, MoveHere, MoveTo, MoveToTrash, NewFolder, OpenCommandPalette, OpenKeyboardShortcuts,
    OpenMcpControlCenter, Quit, Refresh, RenameItem, Reveal, SelectFile, ShowAll, StartPresenting,
    ToggleCheckAutomatically, ToggleFollowFolder, ToggleInspector, ToggleRelated,
    ToggleShowIgnored, ToggleSidebar, Zoom, ZoomIn, ZoomOut, ZoomReset,
};
use crate::theme::Appearance;
use crate::update::UpdateEvent;

/// The name the menus show.
pub(crate) const APP_NAME: &str = "Strikebrain Viewer";

/// What showing a file in the system's file manager is called.
pub(crate) const REVEAL: &str = if cfg!(target_os = "macos") {
    "Reveal in Finder"
} else {
    "Show in File Manager"
};

pub(crate) const REVEAL_SHORT: &str = if cfg!(target_os = "macos") {
    "Reveal"
} else {
    "Show"
};

pub(crate) const REVEAL_DIAGNOSTIC_LOG: &str = if cfg!(target_os = "macos") {
    "Reveal Diagnostic Log"
} else {
    "Show Diagnostic Log"
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum FollowMenu {
    #[default]
    Off,
    Active,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct MenuPanels {
    pub(crate) inspector: bool,
    pub(crate) related: bool,
}

/// What the menu bar shows of the window's state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct MenuBar {
    pub(crate) folder_layout: crate::FolderLayout,
    /// Whether Show Ignored is checked.
    pub(crate) shows_ignored: bool,
    pub(crate) following_folder: FollowMenu,
    /// Whether the View menu offers Show Sidebar.
    pub(crate) explorer_hidden: bool,
    pub(crate) panels: MenuPanels,
    /// Whether Check Automatically is checked.
    pub(crate) check_updates: bool,
    pub(crate) staged_check: Option<bool>,
}

impl Global for MenuBar {}

/// Sets the menu bar as `bar` says: Show Ignored checked while ignored
/// files show, Show Sidebar in place of Hide Sidebar while the explorer is
/// hidden, and Check Automatically checked while updates are checked for
/// automatically.
pub(crate) fn install(bar: MenuBar, cx: &mut App) {
    cx.set_global(bar);
    reinstall(cx);
}

/// Sets the menu bar again, for shortcuts or an appearance that changed.
pub(crate) fn reinstall(cx: &mut App) {
    let bar: MenuBar = cx.try_global().copied().unwrap_or_default();
    cx.set_menus([
        Menu::new(APP_NAME).items([
            MenuItem::action(format!("About {APP_NAME}"), About),
            MenuItem::action("Check for Updates…", CheckForUpdates),
            MenuItem::action("Check Automatically", ToggleCheckAutomatically)
                .checked(bar.check_updates),
            MenuItem::separator(),
            MenuItem::os_submenu("Services", SystemMenuType::Services),
            MenuItem::separator(),
            MenuItem::action(format!("Hide {APP_NAME}"), Hide),
            MenuItem::action("Hide Others", HideOthers),
            MenuItem::action("Show All", ShowAll),
            MenuItem::separator(),
            MenuItem::action(format!("Quit {APP_NAME}"), Quit),
        ]),
        Menu::new("File").items([
            MenuItem::action("Add Folder…", AddFolder),
            MenuItem::action("New Folder", NewFolder),
            MenuItem::separator(),
            MenuItem::action("Rename…", RenameItem),
            MenuItem::action("Move to…", MoveTo),
            MenuItem::action("Move to Trash", MoveToTrash),
            MenuItem::separator(),
            MenuItem::action(REVEAL, Reveal),
            MenuItem::action("Copy Path", CopyPath),
            MenuItem::separator(),
            MenuItem::action("Close Window", CloseWindow),
        ]),
        // The editing commands of the filter input and the code view, which
        // macOS also routes to its own panels, such as the folder picker.
        Menu::new("Edit").items([
            MenuItem::os_action("Undo", Undo, OsAction::Undo),
            MenuItem::os_action("Redo", Redo, OsAction::Redo),
            MenuItem::separator(),
            MenuItem::os_action("Cut", Cut, OsAction::Cut),
            MenuItem::os_action("Copy", Copy, OsAction::Copy),
            MenuItem::os_action("Paste", Paste, OsAction::Paste),
            MenuItem::action("Move Item Here", MoveHere),
            MenuItem::os_action("Select All", SelectAll, OsAction::SelectAll),
            MenuItem::action("Select File", SelectFile).checked(bar.staged_check == Some(true)),
            MenuItem::separator(),
            MenuItem::action("Find in File…", FindInFile),
            MenuItem::action("Filter Sidebar…", FocusSidebarFilter),
        ]),
        view_menu(bar, Appearance::current(cx)),
        Menu::new("Go").items([
            MenuItem::action("Back", GoBack),
            MenuItem::action("Forward", GoForward),
        ]),
        Menu::new("Window").items([
            MenuItem::action("Minimize", Minimize),
            MenuItem::action("Zoom", Zoom),
        ]),
    ]);
}

fn view_menu(bar: MenuBar, appearance: Appearance) -> Menu {
    Menu::new("View").items([
        MenuItem::action(
            if bar.explorer_hidden {
                "Show Sidebar"
            } else {
                "Hide Sidebar"
            },
            ToggleSidebar,
        ),
        MenuItem::separator(),
        MenuItem::action("Command Palette…", OpenCommandPalette),
        MenuItem::action("Search…", crate::keys::OpenSearch),
        MenuItem::action("Index Settings…", crate::keys::ManageContentSearch),
        MenuItem::separator(),
        MenuItem::action("Present", StartPresenting),
        MenuItem::action("Compare Selected", CompareSelected),
        MenuItem::action("Inspector", ToggleInspector).checked(bar.panels.inspector),
        MenuItem::action("Related", ToggleRelated).checked(bar.panels.related),
        MenuItem::separator(),
        MenuItem::action("Zoom In", ZoomIn),
        MenuItem::action("Zoom Out", ZoomOut),
        MenuItem::action("Zoom to Fit", ZoomReset),
        MenuItem::separator(),
        MenuItem::action("Show Ignored", ToggleShowIgnored).checked(bar.shows_ignored),
        MenuItem::action("Follow Folder", ToggleFollowFolder)
            .checked(bar.following_folder == FollowMenu::Active),
        MenuItem::action("Refresh", Refresh),
        MenuItem::separator(),
        MenuItem::action("As Gallery", FolderGalleryView)
            .checked(bar.folder_layout == crate::FolderLayout::Gallery),
        MenuItem::action("As List", FolderListView)
            .checked(bar.folder_layout == crate::FolderLayout::List),
        MenuItem::action("As Storage", FolderStorageView)
            .checked(bar.folder_layout == crate::FolderLayout::Storage),
        MenuItem::action("As Atlas", FolderAtlasView)
            .checked(bar.folder_layout == crate::FolderLayout::Atlas),
        MenuItem::separator(),
        MenuItem::submenu(Menu::new("Appearance").items([
            MenuItem::action("System", AppearanceSystem).checked(appearance == Appearance::System),
            MenuItem::action("Light", AppearanceLight).checked(appearance == Appearance::Light),
            MenuItem::action("Dark", AppearanceDark).checked(appearance == Appearance::Dark),
        ])),
        MenuItem::separator(),
        MenuItem::action("Keyboard Shortcuts…", OpenKeyboardShortcuts),
        MenuItem::action("MCP Server…", OpenMcpControlCenter),
    ])
}

/// About: the application's name and version, in the system's alert.
pub(crate) fn about(_: &About, cx: &mut App) {
    // The app's window, even while another app is in front or it is
    // minimized.
    let Some(window) = cx.active_window().or_else(|| cx.windows().first().copied()) else {
        return;
    };
    let version = format!("Version {}", env!("CARGO_PKG_VERSION"));
    // The action arrives while the window is being updated; the alert
    // waits until that is over.
    cx.defer(move |cx| {
        let shown = window.update(cx, |_, window, cx| {
            drop(window.prompt(PromptLevel::Info, APP_NAME, Some(&version), &["OK"], cx));
        });
        shown.unwrap_or_default();
    });
}

/// What the updater says, in the system's alert: Check for Updates…'s
/// answer when there is nothing to install, up to date with the version or
/// the reason the check failed, and the reason an install failed after the
/// update's button was pressed.
pub(crate) fn update_alert(event: &UpdateEvent, window: &mut Window, cx: &mut App) {
    let (level, message, detail) = match event {
        UpdateEvent::UpToDate(version) => (
            PromptLevel::Info,
            format!("{APP_NAME} is up to date"),
            format!("Version {version}"),
        ),
        UpdateEvent::Ready(_) => return,
        UpdateEvent::CheckFailed(reason) => (
            PromptLevel::Warning,
            "Couldn't check for updates".to_owned(),
            reason.clone(),
        ),
        UpdateEvent::InstallFailed(reason) => (
            PromptLevel::Warning,
            "Couldn't install the update".to_owned(),
            reason.clone(),
        ),
    };
    drop(window.prompt(level, &message, Some(&detail), &["OK"], cx));
}

#[cfg(test)]
mod tests {
    use gpui_kit::{OwnedMenuItem, TestAppContext};

    use super::{MenuBar, install};

    /// Each menu's name and its items: name, then whether checked; a
    /// separator is "-".
    fn menus(cx: &mut TestAppContext) -> Vec<(String, Vec<(String, bool)>)> {
        cx.update(|cx| cx.get_menus().unwrap_or_default())
            .into_iter()
            .map(|menu| {
                let items = menu
                    .items
                    .iter()
                    .map(|item| match item {
                        OwnedMenuItem::Action { name, checked, .. } => (name.clone(), *checked),
                        OwnedMenuItem::Separator => ("-".to_owned(), false),
                        OwnedMenuItem::Submenu(menu) => (menu.name.to_string(), false),
                        OwnedMenuItem::SystemMenu(menu) => (menu.name.to_string(), false),
                    })
                    .collect();
                (menu.name.to_string(), items)
            })
            .collect()
    }

    fn view_checked(menus: &[(String, Vec<(String, bool)>)], label: &str) -> bool {
        menus[3]
            .1
            .iter()
            .find(|(name, _)| name == label)
            .unwrap_or_else(|| panic!("missing View menu item {label}"))
            .1
    }

    #[gpui_kit::test]
    fn the_menu_bar_holds_the_app_file_edit_view_go_and_window_menus(cx: &mut TestAppContext) {
        cx.update(|cx| install(MenuBar::default(), cx));
        let bar = menus(cx);
        let names: Vec<&str> = bar.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            ["Strikebrain Viewer", "File", "Edit", "View", "Go", "Window"]
        );
        let items =
            |ix: usize| -> Vec<&str> { bar[ix].1.iter().map(|(name, _)| name.as_str()).collect() };
        assert_eq!(
            items(0),
            [
                "About Strikebrain Viewer",
                "Check for Updates…",
                "Check Automatically",
                "-",
                "Services",
                "-",
                "Hide Strikebrain Viewer",
                "Hide Others",
                "Show All",
                "-",
                "Quit Strikebrain Viewer"
            ]
        );
        assert_eq!(
            items(1),
            [
                "Add Folder…",
                "New Folder",
                "-",
                "Rename…",
                "Move to…",
                "Move to Trash",
                "-",
                super::REVEAL,
                "Copy Path",
                "-",
                "Close Window"
            ]
        );
        assert_eq!(
            items(2),
            [
                "Undo",
                "Redo",
                "-",
                "Cut",
                "Copy",
                "Paste",
                "Move Item Here",
                "Select All",
                "Select File",
                "-",
                "Find in File…",
                "Filter Sidebar…"
            ]
        );
        assert_eq!(
            items(3),
            [
                "Hide Sidebar",
                "-",
                "Command Palette…",
                "Search…",
                "Index Settings…",
                "-",
                "Present",
                "Compare Selected",
                "Inspector",
                "Related",
                "-",
                "Zoom In",
                "Zoom Out",
                "Zoom to Fit",
                "-",
                "Show Ignored",
                "Follow Folder",
                "Refresh",
                "-",
                "As Gallery",
                "As List",
                "As Storage",
                "As Atlas",
                "-",
                "Appearance",
                "-",
                "Keyboard Shortcuts…",
                "MCP Server…"
            ]
        );
        assert_eq!(items(4), ["Back", "Forward"]);
        assert_eq!(items(5), ["Minimize", "Zoom"]);
        for label in ["Inspector", "Related", "Show Ignored", "Follow Folder"] {
            assert!(!view_checked(&bar, label), "{label} starts unchecked");
        }
        assert!(!bar[0].1[2].1);
    }

    #[gpui_kit::test]
    fn menu_bar_reflects_checked_and_sidebar_states(cx: &mut TestAppContext) {
        let checked = |cx: &mut TestAppContext, bar: MenuBar| {
            cx.update(|cx| install(bar, cx));
            menus(cx)
        };
        let shows_panels = MenuBar {
            panels: super::MenuPanels {
                inspector: true,
                related: true,
            },
            ..MenuBar::default()
        };
        let panels = checked(cx, shows_panels);
        assert!(view_checked(&panels, "Inspector"), "Inspector is checked");
        assert!(view_checked(&panels, "Related"), "Related is checked");
        let shows_ignored = MenuBar {
            shows_ignored: true,
            ..MenuBar::default()
        };
        assert!(
            view_checked(&checked(cx, shows_ignored), "Show Ignored"),
            "Show Ignored is checked"
        );
        let hidden = MenuBar {
            explorer_hidden: true,
            ..MenuBar::default()
        };
        assert_eq!(checked(cx, hidden)[3].1[0].0, "Show Sidebar");
        let automatic = MenuBar {
            check_updates: true,
            ..MenuBar::default()
        };
        assert!(
            checked(cx, automatic)[0].1[2].1,
            "Check Automatically is checked"
        );
        let following = MenuBar {
            following_folder: super::FollowMenu::Active,
            ..MenuBar::default()
        };
        assert!(
            view_checked(&checked(cx, following), "Follow Folder"),
            "Follow Folder is checked"
        );
    }
}

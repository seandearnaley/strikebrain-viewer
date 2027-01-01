//! Keyboard commands: GPUI actions and the keys bound to them.
//!
//! Each pane declares a key context while it holds focus: the explorer's
//! tree `EXPLORER`, its filter input `FILTER` and the stage `STAGE`,
//! or `GALLERY`, `STORAGE`, `ATLAS` or `SEARCH_RESULTS` while the stage
//! shows one of those. The inputs of Stage Search and of Find in File have
//! contexts of their own.
//! Before a tree is on screen (no folder, or the first scans still
//! running) the explorer's body holds focus in the tree's place, in
//! `EXPLORER_BODY`; a folder that cannot be read is a row of the tree.
//! Tab moves between the panes from each of them. Adding a folder,
//! quitting and the other window commands bind everywhere.
//!
//! A command's modifier is ⌘ on macOS and Ctrl elsewhere: `secondary!`
//! writes the key for the platform the app is built for.
//!
//! The stage's code view is the Kit's editor, which takes focus on a click
//! so its text can be selected and copied. It declares the Kit's `Input`
//! context, whose arrows move a caret; `STAGE_EDITOR` binds the stage's
//! keys over them. Both match at the same depth, and these bindings are
//! added after the Kit's, so they win.
//!
//! While presenting, the stage declares `PRESENTATION` instead (and
//! `PRESENTATION_EDITOR` over its editor). Keys the presentation leaves
//! out are bound there to `NoAction`, which hides every binding they have
//! elsewhere: ⌘O, ⌘F, the sidebar's key, Back, Forward, Tab and Enter do
//! nothing until Esc. ⌘Q still quits.

use gpui_kit::component::input::{Copy, Cut, Paste, SelectAll, Undo};
use gpui_kit::component::kbd::Kbd;
use gpui_kit::{Action, KeyBinding, KeyContext, Keystroke, NoAction, Window, actions};

/// The key that runs `action` now: the first, which is the one to show, if it has several.
pub(crate) fn hint(action: &dyn Action, context: Option<&str>, window: &Window) -> Option<String> {
    let context = context.and_then(|context| KeyContext::parse(context).ok());
    let bindings = window.bindings_for_action_in_context(action, context.unwrap_or_default());
    bindings.first().map(shown)
}

pub(crate) fn shown(binding: &KeyBinding) -> String {
    let strokes = binding.keystrokes().iter().map(|key| {
        Kbd::format(&Keystroke {
            modifiers: *key.modifiers(),
            key: key.key().into(),
            key_char: None,
        })
    });
    strokes.collect::<Vec<_>>().join(" ")
}

/// A key with the platform's command modifier: `secondary!("o")` is
/// `cmd-o` on macOS and `ctrl-o` elsewhere. `KeyBinding::new` takes the
/// modifier spelled out; GPUI's own `secondary-` needs an `App` to resolve.
#[cfg(target_os = "macos")]
macro_rules! secondary {
    ($key:literal) => {
        concat!("cmd-", $key)
    };
}
#[cfg(not(target_os = "macos"))]
macro_rules! secondary {
    ($key:literal) => {
        concat!("ctrl-", $key)
    };
}

/// The key context the explorer's tree declares.
pub(crate) const EXPLORER: &str = "Explorer";

pub(crate) const INLINE_RENAME: &str = "InlineRename";

/// The key context around the explorer's filter input.
pub(crate) const FILTER: &str = "Filter";

/// The key context the stage declares while it shows one file.
pub(crate) const STAGE: &str = "Stage";

/// The key context the stage declares while it shows the gallery.
pub(crate) const GALLERY: &str = "Gallery";

/// The key context the stage declares while showing folder storage analysis.
pub(crate) const STORAGE: &str = "Storage";

/// The key context the stage declares while showing the Semantic Atlas canvas.
pub(crate) const ATLAS: &str = "Atlas";

/// The key context the stage declares while showing hybrid search results.
pub(crate) const SEARCH_RESULTS: &str = "SearchResults";

/// The key context around the Stage Search query input.
pub(crate) const SEARCH_INPUT: &str = "SearchInput";

/// The key context around the Stage's floating in-file Find bar.
pub(crate) const STAGE_FIND: &str = "StageFind";

/// The Find input inside the Stage's floating Find bar.
pub(crate) const STAGE_FIND_INPUT: &str = "StageFind > Input";

/// The key context of the explorer's body while no tree is on screen.
pub(crate) const EXPLORER_BODY: &str = "ExplorerBody";

/// The Kit's editor on the stage, while it holds focus.
pub(crate) const STAGE_EDITOR: &str = "Stage > Input";

/// The key context the stage declares while presenting.
pub(crate) const PRESENTATION: &str = "Presentation";

/// The Kit's editor on the stage while presenting, while it holds focus.
pub(crate) const PRESENTATION_EDITOR: &str = "Presentation > Input";

pub(crate) const STAGE_TABLE: &str = "Stage > DataTable";

pub(crate) const PRESENTATION_TABLE: &str = "Presentation > DataTable";

pub(crate) const QUICK_STAGE: &str = "QuickStage";

pub(crate) const QUICK_STAGE_EDITOR: &str = "QuickStage > Input";

pub(crate) const QUICK_STAGE_TABLE: &str = "QuickStage > DataTable";

actions!(
    explorer,
    [
        /// Moves keyboard focus one row up.
        FocusPrevious,
        /// Moves keyboard focus one row down.
        FocusNext,
        /// Moves keyboard focus to the first row.
        FocusFirst,
        /// Moves keyboard focus to the last row.
        FocusLast,
        /// Moves keyboard focus one screen of rows up.
        FocusPreviousPage,
        /// Moves keyboard focus one screen of rows down.
        FocusNextPage,
        /// Opens the focused folder; on an open folder, focuses its first child.
        Expand,
        /// Closes the focused folder; otherwise focuses the parent folder.
        Collapse,
        /// Toggles the checkbox of the focused row, or of the file on the stage.
        ToggleCheck,
        /// Shows the focused file or folder on the stage, opening the folder.
        ShowFile,
        /// Clears the filter query, from the tree.
        ClearFilter,
        /// Esc in the filter input: clears a query, or with none moves focus
        /// to the tree.
        CancelFilter,
        /// Removes the focused top-level row: a folder, or a file opened on
        /// its own.
        RemoveFolder,
        CancelRename,
    ]
);

actions!(
    viewer,
    [
        /// Opens the system folder picker and adds the folders chosen.
        AddFolder,
        /// Quits the application.
        Quit,
        /// Moves keyboard focus to the next pane: filter, tree, stage.
        NextPane,
        /// Moves keyboard focus to the previous pane.
        PreviousPane,
        /// Moves keyboard focus to the filter input (or opens in-file Find when
        /// reading a text or Markdown document on the Stage).
        FocusFilter,
        /// Always shows and focuses the sidebar filter input regardless of what
        /// is on the Stage.
        FocusSidebarFilter,
        /// Opens in-file Find on the active Stage text, code, or Markdown document.
        FindInFile,
        /// Opens and focuses the full-width Stage Search view.
        OpenSearch,
        /// Opens Index Settings.
        ManageContentSearch,
        OpenCommandPalette,
        OpenQuickOpen,
        OpenKeyboardShortcuts,
        OpenMcpControlCenter,
        /// Moves keyboard focus to the explorer's tree.
        FocusExplorer,
        /// Shows the application's name and version.
        About,
        /// Starts the presentation, from the menu bar. Unbound: `Present`
        /// is Space, and a menu item shows its action's key as a shortcut
        /// that the menu would then take from the filter input.
        StartPresenting,
        SelectFile,
        /// Shows or hides the files the ignore rules leave out.
        ToggleShowIgnored,
        ToggleFollowFolder,
        /// Rescans every folder.
        Refresh,
        /// Minimizes the window.
        Minimize,
        /// Zooms the window to fill the screen, or back.
        Zoom,
        /// Closes the window, which quits.
        CloseWindow,
        CloseQuickView,
        DismissQuickView,
        OpenInFullWindow,
        /// Makes the window fullscreen, or windowed again.
        ToggleFullScreen,
        /// Hides the application. macOS.
        Hide,
        /// Hides every other application. macOS.
        HideOthers,
        /// Shows every hidden application. macOS.
        ShowAll,
        /// Shows the file in the system's file manager: the file on the
        /// stage from the stage, the focus row from the explorer.
        Reveal,
        /// Copies that file's or folder's path.
        CopyPath,
        MoveHere,
        MoveTo,
        MoveToTrash,
        RenameItem,
        NewFolder,
        /// Opens every folder: the bar's More menu.
        ExpandAll,
        /// Closes every folder.
        CollapseAll,
        /// Checks every file the filter shows.
        SelectAllFiles,
        /// Unchecks every file, hidden ones included.
        DeselectAll,
        /// Hides the explorer, or shows it again.
        ToggleSidebar,
        /// Shows or hides the Stage Related neighbor rail.
        ToggleRelated,
        ToggleInspector,
        CompareSelected,
        /// Browse the current folder as thumbnails.
        FolderGalleryView,
        /// Browse the current folder in columns.
        FolderListView,
        /// Analyze disk usage of the current folder.
        FolderStorageView,
        /// Explore the current folder as a 2D Semantic Atlas.
        FolderAtlasView,
        /// Zooms in on the image or PDF on the stage.
        ZoomIn,
        /// Zooms out on the image or PDF on the stage.
        ZoomOut,
        /// Fits the image or PDF on the stage to the viewport.
        ZoomReset,
        /// Shows what the stage showed before.
        GoBack,
        /// Shows again what Back left.
        GoForward,
        /// Checks for a newer release now, and says how it went.
        CheckForUpdates,
        /// Turns the automatic checks for updates off, or on again.
        ToggleCheckAutomatically,
        /// Shows the release notes dialog for the offered update.
        ShowUpdate,
        /// Installs the update the bar offers.
        InstallUpdate,
        /// Follow the operating system's light or dark appearance.
        AppearanceSystem,
        /// Always use the light appearance.
        AppearanceLight,
        /// Always use the dark appearance.
        AppearanceDark,
        ToggleWelcomeTips,
    ]
);

actions!(
    stage,
    [
        /// Shows the next file in the gallery.
        NextFile,
        /// Shows the previous file in the gallery.
        PreviousFile,
        /// Scrolls the text on the stage up a step.
        ScrollUp,
        /// Scrolls the text on the stage down a step.
        ScrollDown,
        /// Scrolls the text on the stage up a screen.
        ScrollPageUp,
        /// Scrolls the text on the stage down a screen.
        ScrollPageDown,
        /// Scrolls the text on the stage to its start.
        ScrollToTop,
        /// Scrolls the text on the stage to its end.
        ScrollToBottom,
        /// Starts the presentation of the file on the stage.
        Present,
        /// Ends the presentation.
        LeavePresentation,
        ToggleTable,
        /// Esc in the file view: back to the gallery with two or more files
        /// checked, otherwise to the explorer.
        ShowGallery,
        /// Jumps to the next match in the active in-file Find bar.
        FindNext,
        /// Jumps to the previous match in the active in-file Find bar.
        FindPrevious,
        /// Closes the active in-file Find bar and returns focus to the Stage.
        CloseFind,
        /// Toggles loop mode in the Stage audio waveform player.
        ToggleAudioLoop,
        /// Toggles mute in the Stage audio waveform player.
        ToggleAudioMute,
        /// Esc in the Semantic Atlas: clears lasso, closes inspector, or focuses explorer.
        AtlasDismiss,
    ]
);

actions!(
    gallery,
    [
        /// Moves tile focus one tile back: from a row's first tile to the
        /// end of the row above.
        FocusPreviousTile,
        /// Moves tile focus one tile on: from a row's last tile to the
        /// start of the row below.
        FocusNextTile,
        /// Moves tile focus one row up.
        FocusTileAbove,
        /// Moves tile focus one row down, or to the last tile when the row
        /// below is too short to have one under it.
        FocusTileBelow,
        /// Moves tile focus to the first tile.
        FocusFirstTile,
        /// Moves tile focus to the last tile.
        FocusLastTile,
        /// Moves tile focus a screen of rows up.
        FocusTilePageUp,
        /// Moves tile focus a screen of rows down.
        FocusTilePageDown,
        /// Opens the focused tile's file in the file view.
        OpenTile,
    ]
);

actions!(
    storage,
    [
        /// Moves keyboard focus one row up in the active Storage list.
        StorageFocusPrevious,
        /// Moves keyboard focus one row down in the active Storage list.
        StorageFocusNext,
        /// Moves keyboard focus to the first row in the active Storage list.
        StorageFocusFirst,
        /// Moves keyboard focus to the last row in the active Storage list.
        StorageFocusLast,
        /// Moves keyboard focus one page up in the active Storage list.
        StorageFocusPageUp,
        /// Moves keyboard focus one page down in the active Storage list.
        StorageFocusPageDown,
        /// Activates the focused item in Storage (drill into folder, open file, or filter extension).
        StorageOpenFocused,
        /// Navigates to the parent folder in Storage view.
        StorageParentFolder,
    ]
);

/// The key that toggles fullscreen: the system's own on each platform.
const FULL_SCREEN: &str = if cfg!(target_os = "macos") {
    "ctrl-cmd-f"
} else {
    "f11"
};

/// The key that hides and shows the sidebar: Finder's and Notes' on macOS,
/// the usual Ctrl+B elsewhere.
pub(crate) const SIDEBAR: &str = if cfg!(target_os = "macos") {
    "ctrl-cmd-s"
} else {
    "ctrl-b"
};

/// Back, as Finder and Safari have it on macOS, and as browsers have it
/// elsewhere. The Kit's text input binds `cmd-[` to Outdent but passes it
/// on when it is one line or read-only, as the filter and the code view
/// are, and GPUI then tries the next binding.
pub(crate) const BACK: &str = if cfg!(target_os = "macos") {
    "cmd-["
} else {
    "alt-left"
};

/// Forward: see `BACK`.
pub(crate) const FORWARD: &str = if cfg!(target_os = "macos") {
    "cmd-]"
} else {
    "alt-right"
};

const TRASH_KEY: &str = if cfg!(target_os = "macos") {
    "cmd-backspace"
} else {
    "delete"
};

fn file_op_bindings() -> Vec<KeyBinding> {
    let mut bindings = Vec::new();
    for context in [EXPLORER, GALLERY, STORAGE, ATLAS, SEARCH_RESULTS, STAGE] {
        let ctx = Some(context);
        bindings.extend([
            KeyBinding::new(secondary!("c"), Copy, ctx),
            KeyBinding::new(secondary!("x"), Cut, ctx),
            KeyBinding::new(secondary!("v"), Paste, ctx),
            KeyBinding::new(secondary!("z"), Undo, ctx),
            KeyBinding::new(TRASH_KEY, MoveToTrash, ctx),
            KeyBinding::new(secondary!("shift-m"), MoveTo, ctx),
            KeyBinding::new("f2", RenameItem, ctx),
            KeyBinding::new(secondary!("shift-n"), NewFolder, ctx),
        ]);
        if cfg!(target_os = "macos") {
            bindings.push(KeyBinding::new("alt-cmd-v", MoveHere, ctx));
        }
    }
    bindings
}

/// Keyboard navigation in both thumbnail grids and the folder list.
fn gallery_bindings() -> [KeyBinding; 14] {
    let gallery = Some(GALLERY);
    [
        KeyBinding::new("left", FocusPreviousTile, gallery),
        KeyBinding::new("right", FocusNextTile, gallery),
        KeyBinding::new("up", FocusTileAbove, gallery),
        KeyBinding::new("down", FocusTileBelow, gallery),
        KeyBinding::new("home", FocusFirstTile, gallery),
        KeyBinding::new("end", FocusLastTile, gallery),
        KeyBinding::new("pageup", FocusTilePageUp, gallery),
        KeyBinding::new("pagedown", FocusTilePageDown, gallery),
        KeyBinding::new("enter", OpenTile, gallery),
        KeyBinding::new("space", Present, gallery),
        KeyBinding::new("escape", FocusExplorer, gallery),
        KeyBinding::new(secondary!("f"), FocusFilter, gallery),
        KeyBinding::new("tab", NextPane, gallery),
        KeyBinding::new("shift-tab", PreviousPane, gallery),
    ]
}

/// Keyboard navigation in Storage view: vertical arrows move through the active
/// breakdown or table list while leaving horizontal arrows and Space free for
/// tabs and buttons.
fn storage_bindings() -> [KeyBinding; 13] {
    let storage = Some(STORAGE);
    let parent_shortcut = if cfg!(target_os = "macos") {
        "cmd-up"
    } else {
        "alt-up"
    };
    [
        KeyBinding::new("up", StorageFocusPrevious, storage),
        KeyBinding::new("down", StorageFocusNext, storage),
        KeyBinding::new("home", StorageFocusFirst, storage),
        KeyBinding::new("end", StorageFocusLast, storage),
        KeyBinding::new("pageup", StorageFocusPageUp, storage),
        KeyBinding::new("pagedown", StorageFocusPageDown, storage),
        KeyBinding::new("enter", StorageOpenFocused, storage),
        KeyBinding::new("backspace", StorageParentFolder, storage),
        KeyBinding::new(parent_shortcut, StorageParentFolder, storage),
        KeyBinding::new("escape", FocusExplorer, storage),
        KeyBinding::new(secondary!("f"), FocusFilter, storage),
        KeyBinding::new("tab", NextPane, storage),
        KeyBinding::new("shift-tab", PreviousPane, storage),
    ]
}

/// Keyboard navigation in the Semantic Atlas: Esc dismisses lasso or inspector
/// before returning focus to the explorer, while Tab and Cmd/Ctrl+F match other views.
fn atlas_bindings() -> [KeyBinding; 4] {
    let atlas = Some(ATLAS);
    [
        KeyBinding::new("escape", AtlasDismiss, atlas),
        KeyBinding::new(secondary!("f"), FocusFilter, atlas),
        KeyBinding::new("tab", NextPane, atlas),
        KeyBinding::new("shift-tab", PreviousPane, atlas),
    ]
}

/// Keyboard navigation in Stage Search results.
fn search_results_bindings() -> [KeyBinding; 14] {
    let results = Some(SEARCH_RESULTS);
    [
        KeyBinding::new("left", FocusPreviousTile, results),
        KeyBinding::new("right", FocusNextTile, results),
        KeyBinding::new("up", FocusTileAbove, results),
        KeyBinding::new("down", FocusTileBelow, results),
        KeyBinding::new("home", FocusFirstTile, results),
        KeyBinding::new("end", FocusLastTile, results),
        KeyBinding::new("pageup", FocusTilePageUp, results),
        KeyBinding::new("pagedown", FocusTilePageDown, results),
        KeyBinding::new("enter", OpenTile, results),
        KeyBinding::new("space", Present, results),
        KeyBinding::new("escape", CancelFilter, results),
        KeyBinding::new(secondary!("f"), FocusFilter, results),
        KeyBinding::new("tab", NextPane, results),
        KeyBinding::new("shift-tab", PreviousPane, results),
    ]
}

fn stage_bindings() -> Vec<KeyBinding> {
    let mut bindings = Vec::new();
    // The stage's keys, on the stage and over the editor inside it.
    for stage in [Some(STAGE), Some(STAGE_EDITOR), Some(STAGE_TABLE)] {
        bindings.extend([
            KeyBinding::new("right", NextFile, stage),
            KeyBinding::new("left", PreviousFile, stage),
            KeyBinding::new("up", ScrollUp, stage),
            KeyBinding::new("down", ScrollDown, stage),
            KeyBinding::new("pageup", ScrollPageUp, stage),
            KeyBinding::new("pagedown", ScrollPageDown, stage),
            KeyBinding::new("home", ScrollToTop, stage),
            KeyBinding::new("end", ScrollToBottom, stage),
            KeyBinding::new("space", Present, stage),
            KeyBinding::new("enter", Present, stage),
            KeyBinding::new("x", ToggleCheck, stage),
            KeyBinding::new("t", ToggleTable, stage),
            KeyBinding::new("escape", ShowGallery, stage),
            KeyBinding::new(secondary!("f"), FocusFilter, stage),
            KeyBinding::new("tab", NextPane, stage),
            KeyBinding::new("shift-tab", PreviousPane, stage),
        ]);
    }
    bindings.extend([
        KeyBinding::new("l", ToggleAudioLoop, Some(STAGE)),
        KeyBinding::new("m", ToggleAudioMute, Some(STAGE)),
        KeyBinding::new(secondary!("a"), SelectAll, Some(STAGE)),
    ]);
    for find in [Some(STAGE_FIND), Some(STAGE_FIND_INPUT)] {
        bindings.extend([
            KeyBinding::new("enter", FindNext, find),
            KeyBinding::new("shift-enter", FindPrevious, find),
            KeyBinding::new("escape", CloseFind, find),
            KeyBinding::new(secondary!("f"), FindInFile, find),
            KeyBinding::new("tab", NextPane, find),
            KeyBinding::new("shift-tab", PreviousPane, find),
        ]);
    }
    bindings
}

fn presentation_bindings() -> Vec<KeyBinding> {
    let mut bindings = Vec::new();
    // The presentation's keys, likewise. Space moves on, as in a slideshow.
    for presentation in [
        Some(PRESENTATION),
        Some(PRESENTATION_EDITOR),
        Some(PRESENTATION_TABLE),
    ] {
        bindings.extend([
            KeyBinding::new("right", NextFile, presentation),
            KeyBinding::new("space", NextFile, presentation),
            KeyBinding::new("left", PreviousFile, presentation),
            KeyBinding::new("x", ToggleCheck, presentation),
            KeyBinding::new("t", ToggleTable, presentation),
            KeyBinding::new("up", ScrollUp, presentation),
            KeyBinding::new("down", ScrollDown, presentation),
            KeyBinding::new("pageup", ScrollPageUp, presentation),
            KeyBinding::new("pagedown", ScrollPageDown, presentation),
            KeyBinding::new("home", ScrollToTop, presentation),
            KeyBinding::new("end", ScrollToBottom, presentation),
            KeyBinding::new("escape", LeavePresentation, presentation),
            KeyBinding::new("enter", NoAction, presentation),
            KeyBinding::new(secondary!("f"), NoAction, presentation),
            KeyBinding::new(secondary!("alt-f"), NoAction, presentation),
            KeyBinding::new(secondary!("k"), NoAction, presentation),
            KeyBinding::new(secondary!("shift-f"), NoAction, presentation),
            KeyBinding::new(secondary!("shift-p"), NoAction, presentation),
            KeyBinding::new(secondary!("p"), NoAction, presentation),
            KeyBinding::new(secondary!("/"), NoAction, presentation),
            KeyBinding::new("f1", NoAction, presentation),
            KeyBinding::new(secondary!("o"), NoAction, presentation),
            KeyBinding::new("tab", NoAction, presentation),
            KeyBinding::new("shift-tab", NoAction, presentation),
            KeyBinding::new(SIDEBAR, NoAction, presentation),
            KeyBinding::new(secondary!("shift-l"), NoAction, presentation),
            KeyBinding::new(secondary!("i"), NoAction, presentation),
            KeyBinding::new(secondary!("shift-d"), NoAction, presentation),
            KeyBinding::new(BACK, NoAction, presentation),
            KeyBinding::new(FORWARD, NoAction, presentation),
            KeyBinding::new(TRASH_KEY, NoAction, presentation),
            KeyBinding::new(secondary!("x"), NoAction, presentation),
            KeyBinding::new(secondary!("v"), NoAction, presentation),
            KeyBinding::new(secondary!("z"), NoAction, presentation),
            KeyBinding::new(secondary!("shift-n"), NoAction, presentation),
            KeyBinding::new("f2", NoAction, presentation),
        ]);
        if cfg!(target_os = "macos") {
            bindings.push(KeyBinding::new("alt-cmd-v", NoAction, presentation));
        }
    }
    bindings.extend([
        KeyBinding::new(secondary!("c"), Copy, Some(PRESENTATION)),
        KeyBinding::new(secondary!("a"), SelectAll, Some(PRESENTATION)),
    ]);
    bindings
}

/// Show Ignored's key as the platform reports it. Shift with a symbol's key
/// arrives as the symbol it types, Shift taken out, so `shift-.` alone never
/// matches. macOS needs no second binding: its menu bar matches the key.
const SHOW_IGNORED_TYPED: Option<&str> = if cfg!(target_os = "macos") {
    None
} else {
    Some("ctrl->")
};

fn inline_rename_bindings() -> Vec<KeyBinding> {
    let ctx = Some(INLINE_RENAME);
    let mut bindings = vec![
        KeyBinding::new("escape", CancelRename, ctx),
        KeyBinding::new("space", NoAction, ctx),
        KeyBinding::new("left", NoAction, ctx),
        KeyBinding::new("right", NoAction, ctx),
        KeyBinding::new("up", NoAction, ctx),
        KeyBinding::new("down", NoAction, ctx),
        KeyBinding::new("home", NoAction, ctx),
        KeyBinding::new("end", NoAction, ctx),
        KeyBinding::new("pageup", NoAction, ctx),
        KeyBinding::new("pagedown", NoAction, ctx),
        KeyBinding::new("enter", NoAction, ctx),
        KeyBinding::new("tab", NoAction, ctx),
        KeyBinding::new("shift-tab", NoAction, ctx),
        KeyBinding::new(secondary!("f"), NoAction, ctx),
        KeyBinding::new(TRASH_KEY, NoAction, ctx),
        KeyBinding::new(secondary!("shift-m"), NoAction, ctx),
        KeyBinding::new("f2", NoAction, ctx),
        KeyBinding::new(secondary!("shift-n"), NoAction, ctx),
    ];
    if cfg!(target_os = "macos") {
        bindings.push(KeyBinding::new("alt-cmd-v", NoAction, ctx));
    } else {
        bindings.push(KeyBinding::new(secondary!("backspace"), NoAction, ctx));
    }
    bindings
}

/// Every key binding of the application.
#[must_use]
pub(crate) fn bindings() -> Vec<KeyBinding> {
    let (explorer, filter) = (Some(EXPLORER), Some(FILTER));
    let body = Some(EXPLORER_BODY);
    let mut bindings = vec![
        KeyBinding::new("up", FocusPrevious, explorer),
        KeyBinding::new("down", FocusNext, explorer),
        KeyBinding::new("home", FocusFirst, explorer),
        KeyBinding::new("end", FocusLast, explorer),
        KeyBinding::new("pageup", FocusPreviousPage, explorer),
        KeyBinding::new("pagedown", FocusNextPage, explorer),
        KeyBinding::new("right", Expand, explorer),
        KeyBinding::new("left", Collapse, explorer),
        KeyBinding::new("space", ToggleCheck, explorer),
        KeyBinding::new("enter", ShowFile, explorer),
        KeyBinding::new("escape", ClearFilter, explorer),
        KeyBinding::new(secondary!("f"), FocusFilter, explorer),
        KeyBinding::new("tab", NextPane, explorer),
        KeyBinding::new("shift-tab", PreviousPane, explorer),
        KeyBinding::new("escape", CancelFilter, filter),
        KeyBinding::new("tab", NextPane, filter),
        KeyBinding::new("shift-tab", PreviousPane, filter),
        KeyBinding::new(secondary!("f"), FocusFilter, body),
        KeyBinding::new("tab", NextPane, body),
        KeyBinding::new("shift-tab", PreviousPane, body),
        KeyBinding::new("escape", CancelFilter, Some(SEARCH_INPUT)),
        KeyBinding::new("tab", NextPane, Some(SEARCH_INPUT)),
        KeyBinding::new("shift-tab", PreviousPane, Some(SEARCH_INPUT)),
        KeyBinding::new(secondary!("alt-f"), FocusSidebarFilter, None),
        KeyBinding::new(secondary!("k"), OpenSearch, None),
        KeyBinding::new(secondary!("shift-f"), OpenSearch, None),
        KeyBinding::new(secondary!("shift-p"), OpenCommandPalette, None),
        KeyBinding::new("f1", OpenCommandPalette, None),
        KeyBinding::new(secondary!("p"), OpenQuickOpen, None),
        KeyBinding::new(secondary!("/"), OpenKeyboardShortcuts, None),
        KeyBinding::new(secondary!("o"), AddFolder, None),
        KeyBinding::new(secondary!("q"), Quit, None),
        KeyBinding::new(secondary!("w"), CloseWindow, None),
        KeyBinding::new(secondary!("r"), Refresh, None),
        // Finder's key for its hidden files. See `SHOW_IGNORED_TYPED`.
        KeyBinding::new(secondary!("shift-."), ToggleShowIgnored, None),
        KeyBinding::new(secondary!("shift-r"), Reveal, None),
        KeyBinding::new(secondary!("alt-c"), CopyPath, None),
        KeyBinding::new(FULL_SCREEN, ToggleFullScreen, None),
        KeyBinding::new(SIDEBAR, ToggleSidebar, None),
        KeyBinding::new(secondary!("shift-l"), ToggleRelated, None),
        KeyBinding::new(secondary!("i"), ToggleInspector, None),
        KeyBinding::new(secondary!("shift-d"), CompareSelected, None),
        KeyBinding::new(secondary!("1"), FolderGalleryView, None),
        KeyBinding::new(secondary!("2"), FolderListView, None),
        KeyBinding::new(secondary!("3"), FolderStorageView, None),
        KeyBinding::new(secondary!("4"), FolderAtlasView, None),
        KeyBinding::new(secondary!("="), ZoomIn, None),
        KeyBinding::new(secondary!("+"), ZoomIn, None),
        KeyBinding::new(secondary!("-"), ZoomOut, None),
        KeyBinding::new(secondary!("0"), ZoomReset, None),
        KeyBinding::new(BACK, GoBack, None),
        KeyBinding::new(FORWARD, GoForward, None),
    ];
    // First, so the menus show the key as `shift-.`, which is bound last.
    if let Some(typed) = SHOW_IGNORED_TYPED {
        bindings.insert(0, KeyBinding::new(typed, ToggleShowIgnored, None));
    }
    // Keys only macOS has a convention for.
    if cfg!(target_os = "macos") {
        bindings.extend([
            KeyBinding::new("cmd-m", Minimize, None),
            KeyBinding::new("cmd-h", Hide, None),
            KeyBinding::new("alt-cmd-h", HideOthers, None),
        ]);
    }
    if !cfg!(target_os = "macos") {
        bindings.push(KeyBinding::new(
            secondary!("backspace"),
            RemoveFolder,
            explorer,
        ));
    }
    bindings.extend(file_op_bindings());
    bindings.extend(inline_rename_bindings());
    bindings.extend(stage_bindings());
    bindings.extend(gallery_bindings());
    bindings.extend(storage_bindings());
    bindings.extend(atlas_bindings());
    bindings.extend(search_results_bindings());
    bindings.extend(quick_stage_bindings());
    bindings.extend(presentation_bindings());
    bindings
}

fn quick_stage_bindings() -> Vec<KeyBinding> {
    let mut bindings = Vec::new();
    for quick in [
        Some(QUICK_STAGE),
        Some(QUICK_STAGE_EDITOR),
        Some(QUICK_STAGE_TABLE),
    ] {
        bindings.extend([
            KeyBinding::new("space", CloseQuickView, quick),
            KeyBinding::new("escape", DismissQuickView, quick),
            KeyBinding::new("enter", OpenInFullWindow, quick),
            KeyBinding::new("up", ScrollUp, quick),
            KeyBinding::new("down", ScrollDown, quick),
            KeyBinding::new("pageup", ScrollPageUp, quick),
            KeyBinding::new("pagedown", ScrollPageDown, quick),
            KeyBinding::new("home", ScrollToTop, quick),
            KeyBinding::new("end", ScrollToBottom, quick),
            KeyBinding::new("t", ToggleTable, quick),
            KeyBinding::new(secondary!("f"), FindInFile, quick),
        ]);
    }
    bindings.extend([
        KeyBinding::new("l", ToggleAudioLoop, Some(QUICK_STAGE)),
        KeyBinding::new("m", ToggleAudioMute, Some(QUICK_STAGE)),
        KeyBinding::new(secondary!("c"), Copy, Some(QUICK_STAGE)),
        KeyBinding::new(secondary!("a"), SelectAll, Some(QUICK_STAGE)),
    ]);
    bindings
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{Action, Keystroke};

    /// The binding for exactly `key` in `context`, if any.
    fn binding(key: &'static str, context: Option<&str>) -> Option<KeyBinding> {
        let typed = [Keystroke::parse(key).unwrap()];
        bindings().into_iter().find(|binding| {
            binding.match_keystrokes(&typed) == Some(false)
                && binding.predicate().map(|predicate| predicate.to_string())
                    == context.map(str::to_owned)
        })
    }

    fn assert_bound(key: &'static str, context: Option<&str>, action: &dyn Action) {
        let binding =
            binding(key, context).unwrap_or_else(|| panic!("{key} is not bound in {context:?}"));
        assert!(
            binding.action().partial_eq(action),
            "{key} in {context:?} is bound to {}, not {}",
            binding.action().name(),
            action.name()
        );
    }

    #[test]
    fn arrows_move_focus_and_open_or_close_folders_in_the_explorer() {
        assert_bound("up", Some(EXPLORER), &FocusPrevious);
        assert_bound("down", Some(EXPLORER), &FocusNext);
        assert_bound("right", Some(EXPLORER), &Expand);
        assert_bound("left", Some(EXPLORER), &Collapse);
    }

    #[test]
    fn home_end_and_page_keys_jump_in_the_explorer() {
        assert_bound("home", Some(EXPLORER), &FocusFirst);
        assert_bound("end", Some(EXPLORER), &FocusLast);
        assert_bound("pageup", Some(EXPLORER), &FocusPreviousPage);
        assert_bound("pagedown", Some(EXPLORER), &FocusNextPage);
    }

    #[test]
    fn space_checks_and_enter_shows_in_the_explorer() {
        assert_bound("space", Some(EXPLORER), &ToggleCheck);
        assert_bound("enter", Some(EXPLORER), &ShowFile);
    }

    #[test]
    fn escape_clears_the_filter_or_leaves_it_and_command_f_finds_it() {
        assert_bound("escape", Some(EXPLORER), &ClearFilter);
        assert_bound("escape", Some(FILTER), &CancelFilter);
        assert_bound("escape", Some(STAGE), &ShowGallery);
        assert_bound("escape", Some(GALLERY), &FocusExplorer);
        assert_bound(secondary!("f"), Some(EXPLORER), &FocusFilter);
        assert_bound(secondary!("f"), Some(STAGE), &FocusFilter);
        assert_bound(secondary!("f"), Some(EXPLORER_BODY), &FocusFilter);
    }

    #[test]
    fn the_stage_moves_between_files_scrolls_and_presents_over_its_editor_too() {
        for context in [STAGE, STAGE_EDITOR, STAGE_TABLE] {
            assert_bound("right", Some(context), &NextFile);
            assert_bound("left", Some(context), &PreviousFile);
            assert_bound("up", Some(context), &ScrollUp);
            assert_bound("down", Some(context), &ScrollDown);
            assert_bound("pageup", Some(context), &ScrollPageUp);
            assert_bound("pagedown", Some(context), &ScrollPageDown);
            assert_bound("home", Some(context), &ScrollToTop);
            assert_bound("end", Some(context), &ScrollToBottom);
            assert_bound("space", Some(context), &Present);
            assert_bound("enter", Some(context), &Present);
            assert_bound("x", Some(context), &ToggleCheck);
            assert_bound("t", Some(context), &ToggleTable);
            assert_bound("escape", Some(context), &ShowGallery);
            assert_bound(secondary!("f"), Some(context), &FocusFilter);
        }
    }

    #[test]
    fn the_gallery_moves_tile_focus_opens_and_presents() {
        let gallery = Some(GALLERY);
        assert_bound("left", gallery, &FocusPreviousTile);
        assert_bound("right", gallery, &FocusNextTile);
        assert_bound("up", gallery, &FocusTileAbove);
        assert_bound("down", gallery, &FocusTileBelow);
        assert_bound("home", gallery, &FocusFirstTile);
        assert_bound("end", gallery, &FocusLastTile);
        assert_bound("pageup", gallery, &FocusTilePageUp);
        assert_bound("pagedown", gallery, &FocusTilePageDown);
        assert_bound("enter", gallery, &OpenTile);
        assert_bound("space", gallery, &Present);
        assert_bound("escape", gallery, &FocusExplorer);
        assert_bound(secondary!("f"), gallery, &FocusFilter);
    }

    #[test]
    fn the_quick_window_closes_on_space_or_escape_and_opens_full_on_enter() {
        for context in [QUICK_STAGE, QUICK_STAGE_EDITOR, QUICK_STAGE_TABLE] {
            assert_bound("space", Some(context), &CloseQuickView);
            assert_bound("escape", Some(context), &DismissQuickView);
            assert_bound("enter", Some(context), &OpenInFullWindow);
            assert_bound("up", Some(context), &ScrollUp);
            assert_bound("down", Some(context), &ScrollDown);
            assert_bound("t", Some(context), &ToggleTable);
            assert_bound(secondary!("f"), Some(context), &FindInFile);
        }
        assert_bound("l", Some(QUICK_STAGE), &ToggleAudioLoop);
        assert_bound("m", Some(QUICK_STAGE), &ToggleAudioMute);
        assert_bound(secondary!("c"), Some(QUICK_STAGE), &Copy);
        assert_bound(secondary!("a"), Some(QUICK_STAGE), &SelectAll);
        assert_bound(secondary!("a"), Some(STAGE), &SelectAll);
    }

    #[test]
    fn the_presentation_moves_scrolls_and_leaves_over_its_editor_too() {
        for context in [PRESENTATION, PRESENTATION_EDITOR, PRESENTATION_TABLE] {
            assert_bound("right", Some(context), &NextFile);
            assert_bound("space", Some(context), &NextFile);
            assert_bound("left", Some(context), &PreviousFile);
            assert_bound("x", Some(context), &ToggleCheck);
            assert_bound("t", Some(context), &ToggleTable);
            assert_bound("up", Some(context), &ScrollUp);
            assert_bound("down", Some(context), &ScrollDown);
            assert_bound("pageup", Some(context), &ScrollPageUp);
            assert_bound("pagedown", Some(context), &ScrollPageDown);
            assert_bound("home", Some(context), &ScrollToTop);
            assert_bound("end", Some(context), &ScrollToBottom);
            assert_bound("escape", Some(context), &LeavePresentation);
        }
        assert_bound(secondary!("c"), Some(PRESENTATION), &Copy);
        assert_bound(secondary!("a"), Some(PRESENTATION), &SelectAll);
    }

    #[test]
    fn stage_find_bar_keys_navigate_and_dismiss() {
        for context in [STAGE_FIND, STAGE_FIND_INPUT] {
            assert_bound("enter", Some(context), &FindNext);
            assert_bound("shift-enter", Some(context), &FindPrevious);
            assert_bound("escape", Some(context), &CloseFind);
            assert_bound(secondary!("f"), Some(context), &FindInFile);
        }
    }

    #[test]
    fn the_presentation_hides_the_keys_it_leaves_out_but_not_quit() {
        for context in [PRESENTATION, PRESENTATION_EDITOR, PRESENTATION_TABLE] {
            for key in [
                "enter",
                secondary!("f"),
                secondary!("alt-f"),
                secondary!("k"),
                secondary!("shift-f"),
                secondary!("shift-p"),
                secondary!("p"),
                secondary!("/"),
                "f1",
                secondary!("o"),
                "tab",
                "shift-tab",
                SIDEBAR,
                BACK,
                FORWARD,
            ] {
                assert_bound(key, Some(context), &NoAction);
            }
            assert!(binding(secondary!("q"), Some(context)).is_none());
        }
    }

    #[test]
    fn tab_and_shift_tab_move_between_panes_from_each_pane() {
        for context in [
            EXPLORER,
            FILTER,
            STAGE,
            STAGE_EDITOR,
            GALLERY,
            ATLAS,
            EXPLORER_BODY,
        ] {
            assert_bound("tab", Some(context), &NextPane);
            assert_bound("shift-tab", Some(context), &PreviousPane);
        }
        assert_bound("escape", Some(ATLAS), &AtlasDismiss);
        assert_bound(secondary!("f"), Some(ATLAS), &FocusFilter);
    }

    #[test]
    fn command_backspace_removes_a_folder_in_the_explorer() {
        if cfg!(target_os = "macos") {
            assert_bound("cmd-backspace", Some(EXPLORER), &MoveToTrash);
            assert_bound("cmd-backspace", Some(STAGE), &MoveToTrash);
            assert_bound("alt-cmd-v", Some(EXPLORER), &MoveHere);
        } else {
            assert_bound("ctrl-backspace", Some(EXPLORER), &RemoveFolder);
            assert!(binding("ctrl-backspace", Some(STAGE)).is_none());
            assert_bound("delete", Some(EXPLORER), &MoveToTrash);
        }
        assert_bound(secondary!("c"), Some(EXPLORER), &Copy);
        assert_bound(secondary!("x"), Some(EXPLORER), &Cut);
        assert_bound(secondary!("v"), Some(EXPLORER), &Paste);
        assert_bound(secondary!("z"), Some(EXPLORER), &Undo);
        assert_bound("f2", Some(EXPLORER), &RenameItem);
        assert_bound(secondary!("shift-m"), Some(EXPLORER), &MoveTo);
        assert_bound(secondary!("shift-m"), Some(STAGE), &MoveTo);
        assert_bound(secondary!("shift-n"), Some(EXPLORER), &NewFolder);
    }

    #[test]
    fn the_window_commands_work_everywhere() {
        assert_bound(secondary!("alt-f"), None, &FocusSidebarFilter);
        assert_bound(secondary!("k"), None, &OpenSearch);
        assert_bound(secondary!("shift-f"), None, &OpenSearch);
        assert_bound(secondary!("shift-p"), None, &OpenCommandPalette);
        assert_bound("f1", None, &OpenCommandPalette);
        assert_bound(secondary!("p"), None, &OpenQuickOpen);
        assert_bound(secondary!("/"), None, &OpenKeyboardShortcuts);
        assert_bound(secondary!("o"), None, &AddFolder);
        assert_bound(secondary!("q"), None, &Quit);
        assert_bound(secondary!("w"), None, &CloseWindow);
        assert_bound(secondary!("r"), None, &Refresh);
        assert_bound(secondary!("shift-."), None, &ToggleShowIgnored);
        assert_bound(secondary!("shift-r"), None, &Reveal);
        assert_bound(secondary!("alt-c"), None, &CopyPath);
        assert_bound(secondary!("shift-d"), None, &CompareSelected);
        assert_bound(FULL_SCREEN, None, &ToggleFullScreen);
        assert_bound(SIDEBAR, None, &ToggleSidebar);
        assert_bound(BACK, None, &GoBack);
        assert_bound(FORWARD, None, &GoForward);
    }

    #[test]
    fn a_command_takes_the_platforms_modifier() {
        let modifier = if cfg!(target_os = "macos") {
            "cmd"
        } else {
            "ctrl"
        };
        assert_eq!(secondary!("o"), format!("{modifier}-o"));
    }

    /// A key with Shift and a symbol is never typed as such: see
    /// `SHOW_IGNORED_TYPED`.
    #[test]
    fn only_show_ignored_names_shift_with_a_symbol() {
        for binding in bindings() {
            for keystroke in binding.keystrokes() {
                let symbol = keystroke.key().chars().all(|c| c.is_ascii_punctuation());
                assert!(
                    !(symbol && keystroke.modifiers().shift)
                        || binding.action().partial_eq(&ToggleShowIgnored),
                    "{} can never be pressed as {keystroke:?}",
                    binding.action().name()
                );
            }
        }
        if let Some(typed) = SHOW_IGNORED_TYPED {
            assert_bound(typed, None, &ToggleShowIgnored);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn minimize_and_hide_take_their_mac_keys() {
        assert_bound("cmd-m", None, &Minimize);
        assert_bound("cmd-h", None, &Hide);
        assert_bound("alt-cmd-h", None, &HideOthers);
    }

    #[test]
    fn the_menu_only_actions_have_no_key() {
        let actions: [&dyn Action; 17] = [
            &About,
            &StartPresenting,
            &SelectFile,
            &Zoom,
            &ShowAll,
            &ExpandAll,
            &CollapseAll,
            &SelectAllFiles,
            &DeselectAll,
            &CheckForUpdates,
            &ToggleCheckAutomatically,
            &ShowUpdate,
            &InstallUpdate,
            &AppearanceSystem,
            &AppearanceLight,
            &AppearanceDark,
            &OpenMcpControlCenter,
        ];
        for action in actions {
            assert!(
                bindings()
                    .iter()
                    .all(|binding| !binding.action().partial_eq(action)),
                "{} is bound",
                action.name()
            );
        }
    }

    #[test]
    fn inline_rename_suppresses_explorer_keys_and_atlas_receives_file_ops() {
        assert_bound("escape", Some(INLINE_RENAME), &CancelRename);
        for key in [
            "space",
            "left",
            "right",
            "up",
            "down",
            "enter",
            secondary!("f"),
        ] {
            assert_bound(key, Some(INLINE_RENAME), &NoAction);
        }
        assert_bound(secondary!("c"), Some(ATLAS), &Copy);
        assert_bound(TRASH_KEY, Some(ATLAS), &MoveToTrash);
        assert_bound("f2", Some(ATLAS), &RenameItem);
    }

    #[test]
    fn no_key_is_bound_twice_in_one_context() {
        let all = bindings();
        for (ix, a) in all.iter().enumerate() {
            for b in &all[ix + 1..] {
                let same_keys = a.keystrokes() == b.keystrokes();
                let same_context =
                    a.predicate().map(|p| p.to_string()) == b.predicate().map(|p| p.to_string());
                assert!(
                    !(same_keys && same_context),
                    "{} and {} share a key and a context",
                    a.action().name(),
                    b.action().name()
                );
            }
        }
    }
}

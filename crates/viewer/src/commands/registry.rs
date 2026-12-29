use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use gpui_kit::Action;
use gpui_kit::component::input::{Copy, Cut, Paste, SelectAll, Undo};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::params::{
    self, AppearanceParam, CompareFoldersParam, CompassAxesParam, FilterKindParam,
    FilterQueryParam, FindSimilarParam, FindTextParam, FocusPaneParam, FolderLayoutParam,
    FolderPolicyParam, IdOrNameParam, NewFolderParam, OpenPaletteParam, OptionalPathParam,
    PathParam, PathsParam, RebindShortcutParam, RelatedParam, RenameParam, ResetShortcutParam,
    SaveSmartViewParam, SearchQueryParam, SeekParam, SelectionPathsParam, SortParam,
    StorageChartParam, StorageTabParam, SubfolderPolicyParam, TileCropParam, TileSizeParam,
    TransferParam, UndoParam,
};
use crate::keys::{
    self, About, AddFolder, AppearanceDark, AppearanceLight, AppearanceSystem, AtlasDismiss,
    CancelFilter, CancelRename, CheckForUpdates, ClearFilter, CloseFind, CloseQuickView,
    CloseWindow, Collapse, CollapseAll, CompareSelected, CopyPath, DeselectAll, DismissQuickView,
    Expand, ExpandAll, FindInFile, FindNext, FindPrevious, FocusExplorer, FocusFilter, FocusFirst,
    FocusFirstTile, FocusLast, FocusLastTile, FocusNext, FocusNextPage, FocusNextTile,
    FocusPrevious, FocusPreviousPage, FocusPreviousTile, FocusSidebarFilter, FocusTileAbove,
    FocusTileBelow, FocusTilePageDown, FocusTilePageUp, FolderAtlasView, FolderGalleryView,
    FolderListView, FolderStorageView, GoBack, GoForward, Hide, HideOthers, InstallUpdate,
    LeavePresentation, ManageContentSearch, Minimize, MoveHere, MoveTo, MoveToTrash, NewFolder,
    NextFile, NextPane, OpenCommandPalette, OpenInFullWindow, OpenKeyboardShortcuts,
    OpenMcpControlCenter, OpenQuickOpen, OpenSearch, OpenTile, Present, PreviousFile, PreviousPane,
    Quit, Refresh, RemoveFolder, RenameItem, Reveal, ScrollDown, ScrollPageDown, ScrollPageUp,
    ScrollToBottom, ScrollToTop, ScrollUp, SelectAllFiles, SelectFile, ShowAll, ShowFile,
    ShowGallery, ShowUpdate, StartPresenting, StorageFocusFirst, StorageFocusLast,
    StorageFocusNext, StorageFocusPageDown, StorageFocusPageUp, StorageFocusPrevious,
    StorageOpenFocused, StorageParentFolder, ToggleAudioLoop, ToggleAudioMute, ToggleCheck,
    ToggleCheckAutomatically, ToggleFollowFolder, ToggleFullScreen, ToggleInspector, ToggleRelated,
    ToggleShowIgnored, ToggleSidebar, ToggleTable, ToggleWelcomeTips, Zoom, ZoomIn, ZoomOut,
    ZoomReset,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CommandCategory {
    Workspace,
    Navigation,
    View,
    FilterAndSort,
    Selection,
    Organize,
    Search,
    Atlas,
    Storage,
    MediaAndDoc,
    IndexAndAi,
    System,
}

impl CommandCategory {
    #[must_use]
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Workspace => "Workspace",
            Self::Navigation => "Navigation",
            Self::View => "View",
            Self::FilterAndSort => "Filter & Sort",
            Self::Selection => "Selection",
            Self::Organize => "Organize",
            Self::Search => "Search & Discovery",
            Self::Atlas => "Semantic Atlas",
            Self::Storage => "Storage",
            Self::MediaAndDoc => "Media & Documents",
            Self::IndexAndAi => "Index & AI",
            Self::System => "System & Control",
        }
    }

    #[must_use]
    pub(crate) const fn id(self) -> &'static str {
        match self {
            Self::Workspace => "workspace",
            Self::Navigation => "navigation",
            Self::View => "view",
            Self::FilterAndSort => "filter_and_sort",
            Self::Selection => "selection",
            Self::Organize => "organize",
            Self::Search => "search",
            Self::Atlas => "atlas",
            Self::Storage => "storage",
            Self::MediaAndDoc => "media_and_doc",
            Self::IndexAndAi => "index_and_ai",
            Self::System => "system",
        }
    }

    #[must_use]
    pub(crate) fn from_id(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "workspace" => Some(Self::Workspace),
            "navigation" | "nav" => Some(Self::Navigation),
            "view" => Some(Self::View),
            "filter_and_sort" | "filter" | "sort" => Some(Self::FilterAndSort),
            "selection" => Some(Self::Selection),
            "organize" | "file" | "files" => Some(Self::Organize),
            "search" | "discovery" => Some(Self::Search),
            "atlas" => Some(Self::Atlas),
            "storage" => Some(Self::Storage),
            "media_and_doc" | "media" | "doc" | "documents" => Some(Self::MediaAndDoc),
            "index_and_ai" | "index" | "ai" => Some(Self::IndexAndAi),
            "system" | "mcp" | "shortcuts" | "palette" => Some(Self::System),
            _ => None,
        }
    }

    #[must_use]
    pub(crate) const fn all() -> &'static [Self] {
        &[
            Self::Workspace,
            Self::Navigation,
            Self::View,
            Self::FilterAndSort,
            Self::Selection,
            Self::Organize,
            Self::Search,
            Self::Atlas,
            Self::Storage,
            Self::MediaAndDoc,
            Self::IndexAndAi,
            Self::System,
        ]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SafetyTier {
    ReadOnly = 0,
    UiNavigation = 1,
    ReversibleFilesystem = 2,
    InteractiveOnly = 3,
}

impl SafetyTier {
    #[must_use]
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::UiNavigation => "ui_navigation",
            Self::ReversibleFilesystem => "reversible_filesystem",
            Self::InteractiveOnly => "interactive_only",
        }
    }

    #[must_use]
    pub(crate) fn from_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "read_only" | "readonly" | "tier0" | "0" => Some(Self::ReadOnly),
            "ui_navigation" | "ui" | "tier1" | "1" => Some(Self::UiNavigation),
            "reversible_filesystem" | "organize" | "tier2" | "2" => {
                Some(Self::ReversibleFilesystem)
            }
            "interactive_only" | "blocked" | "tier3" | "3" => Some(Self::InteractiveOnly),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CommandPaletteVisibility {
    Visible,
    ContextualOnly,
    HiddenInternal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TargetPlatform {
    Any,
    MacOs,
    NonMacOs,
}

impl TargetPlatform {
    #[must_use]
    pub(crate) const fn matches_current(self) -> bool {
        match self {
            Self::Any => true,
            Self::MacOs => cfg!(target_os = "macos"),
            Self::NonMacOs => !cfg!(target_os = "macos"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ContextScope {
    Global,
    Explorer,
    ExplorerBody,
    Filter,
    Stage,
    StageEditor,
    StageTable,
    StageFind,
    StageFindInput,
    Gallery,
    Storage,
    Atlas,
    SearchResults,
    SearchInput,
    Presentation,
    QuickStage,
    InlineRename,
}

impl ContextScope {
    #[must_use]
    pub(crate) const fn gpui_context(self) -> Option<&'static str> {
        match self {
            Self::Global => None,
            Self::Explorer => Some(keys::EXPLORER),
            Self::ExplorerBody => Some(keys::EXPLORER_BODY),
            Self::Filter => Some(keys::FILTER),
            Self::Stage => Some(keys::STAGE),
            Self::StageEditor => Some(keys::STAGE_EDITOR),
            Self::StageTable => Some(keys::STAGE_TABLE),
            Self::StageFind => Some(keys::STAGE_FIND),
            Self::StageFindInput => Some(keys::STAGE_FIND_INPUT),
            Self::Gallery => Some(keys::GALLERY),
            Self::Storage => Some(keys::STORAGE),
            Self::Atlas => Some(keys::ATLAS),
            Self::SearchResults => Some(keys::SEARCH_RESULTS),
            Self::SearchInput => Some(keys::SEARCH_INPUT),
            Self::Presentation => Some(keys::PRESENTATION),
            Self::QuickStage => Some(keys::QUICK_STAGE),
            Self::InlineRename => Some(keys::INLINE_RENAME),
        }
    }

    #[must_use]
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Global => "Global",
            Self::Explorer => "Explorer",
            Self::ExplorerBody => "Explorer (Empty)",
            Self::Filter => "Sidebar Filter",
            Self::Stage => "Stage",
            Self::StageEditor => "Stage Editor",
            Self::StageTable => "Stage Table",
            Self::StageFind => "Find in File",
            Self::StageFindInput => "Find Input",
            Self::Gallery => "Gallery",
            Self::Storage => "Storage",
            Self::Atlas => "Semantic Atlas",
            Self::SearchResults => "Search Results",
            Self::SearchInput => "Search Input",
            Self::Presentation => "Presentation",
            Self::QuickStage => "Quick View",
            Self::InlineRename => "Inline Rename",
        }
    }

    #[must_use]
    pub(crate) fn parse_gpui_context(raw: Option<&str>) -> Option<Self> {
        let Some(name) = raw else {
            return Some(Self::Global);
        };
        match name.trim() {
            "" | "Global" | "global" => Some(Self::Global),
            keys::EXPLORER => Some(Self::Explorer),
            keys::EXPLORER_BODY => Some(Self::ExplorerBody),
            keys::FILTER => Some(Self::Filter),
            keys::STAGE => Some(Self::Stage),
            keys::STAGE_EDITOR => Some(Self::StageEditor),
            keys::STAGE_TABLE => Some(Self::StageTable),
            keys::STAGE_FIND => Some(Self::StageFind),
            keys::STAGE_FIND_INPUT => Some(Self::StageFindInput),
            keys::GALLERY => Some(Self::Gallery),
            keys::STORAGE => Some(Self::Storage),
            keys::ATLAS => Some(Self::Atlas),
            keys::SEARCH_RESULTS => Some(Self::SearchResults),
            keys::SEARCH_INPUT => Some(Self::SearchInput),
            keys::PRESENTATION => Some(Self::Presentation),
            keys::QUICK_STAGE => Some(Self::QuickStage),
            keys::INLINE_RENAME => Some(Self::InlineRename),
            _ => None,
        }
    }

    #[must_use]
    pub(crate) const fn overlaps(self, other: Self) -> bool {
        if matches!(self, Self::Global) || matches!(other, Self::Global) {
            return true;
        }
        if self as u8 == other as u8 {
            return true;
        }
        matches!(
            (self, other),
            (Self::Stage, Self::StageEditor | Self::StageTable)
                | (Self::StageEditor | Self::StageTable, Self::Stage)
                | (Self::StageFind, Self::StageFindInput)
                | (Self::StageFindInput, Self::StageFind)
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PlatformBinding {
    pub(crate) keys: &'static str,
    pub(crate) context: ContextScope,
    pub(crate) platform: TargetPlatform,
}

impl PlatformBinding {
    const fn any(keys: &'static str, context: ContextScope) -> Self {
        Self {
            keys,
            context,
            platform: TargetPlatform::Any,
        }
    }

    const fn mac(keys: &'static str, context: ContextScope) -> Self {
        Self {
            keys,
            context,
            platform: TargetPlatform::MacOs,
        }
    }

    const fn non_mac(keys: &'static str, context: ContextScope) -> Self {
        Self {
            keys,
            context,
            platform: TargetPlatform::NonMacOs,
        }
    }
}

#[derive(Clone)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "command capability flags represent independent MCP, keymap, and undo attributes"
)]
pub(crate) struct CommandSpec {
    pub(crate) id: &'static str,
    pub(crate) title: &'static str,
    pub(crate) category: CommandCategory,
    pub(crate) summary: &'static str,
    pub(crate) keywords: &'static [&'static str],
    pub(crate) safety_tier: SafetyTier,
    pub(crate) palette: CommandPaletteVisibility,
    pub(crate) rebindable: bool,
    pub(crate) supports_undo: bool,
    pub(crate) supports_dry_run: bool,
    pub(crate) mcp_exposed: bool,
    pub(crate) offline_capable: bool,
    pub(crate) gpui_action: Option<fn() -> Box<dyn Action>>,
    pub(crate) gpui_action_name: Option<&'static str>,
    pub(crate) params_schema: Option<fn() -> Value>,
    pub(crate) default_bindings: Vec<PlatformBinding>,
}

impl std::fmt::Debug for CommandSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommandSpec")
            .field("id", &self.id)
            .field("title", &self.title)
            .field("category", &self.category)
            .field("safety_tier", &self.safety_tier)
            .finish_non_exhaustive()
    }
}

impl CommandSpec {
    #[must_use]
    pub(crate) fn has_params(&self) -> bool {
        self.params_schema.is_some()
    }

    #[must_use]
    pub(crate) fn build_gpui_action(&self) -> Option<Box<dyn Action>> {
        self.gpui_action.map(|f| f())
    }

    #[must_use]
    pub(crate) fn active_default_bindings(&self) -> Vec<PlatformBinding> {
        self.default_bindings
            .iter()
            .copied()
            .filter(|b| b.platform.matches_current())
            .collect()
    }
}

pub(crate) struct CommandRegistry {
    specs: Vec<CommandSpec>,
    by_id: HashMap<&'static str, usize>,
}

impl std::fmt::Debug for CommandRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommandRegistry")
            .field("count", &self.specs.len())
            .finish_non_exhaustive()
    }
}

static REGISTRY: LazyLock<CommandRegistry> = LazyLock::new(CommandRegistry::build);

impl CommandRegistry {
    #[must_use]
    pub(crate) fn global() -> &'static Self {
        &REGISTRY
    }

    #[must_use]
    pub(crate) fn all(&self) -> &[CommandSpec] {
        &self.specs
    }

    #[must_use]
    pub(crate) fn get(&self, id: &str) -> Option<&CommandSpec> {
        self.by_id.get(id).map(|&ix| &self.specs[ix])
    }

    #[must_use]
    pub(crate) fn category_counts(&self, mcp_only: bool) -> Vec<(CommandCategory, usize)> {
        CommandCategory::all()
            .iter()
            .copied()
            .map(|cat| {
                let n = self
                    .specs
                    .iter()
                    .filter(|s| s.category == cat && (!mcp_only || s.mcp_exposed))
                    .count();
                (cat, n)
            })
            .filter(|&(_, n)| n > 0)
            .collect()
    }

    fn build() -> Self {
        let specs = build_specs();
        let mut by_id = HashMap::with_capacity(specs.len());
        for (ix, spec) in specs.iter().enumerate() {
            let prev = by_id.insert(spec.id, ix);
            debug_assert!(prev.is_none(), "duplicate command id {}", spec.id);
        }
        Self { specs, by_id }
    }
}

fn action_box<A: Action + Default + 'static>() -> Box<dyn Action> {
    Box::new(A::default())
}

#[expect(
    clippy::too_many_arguments,
    reason = "declarative command specification builder"
)]
fn action_spec<A: Action + Default + 'static>(
    id: &'static str,
    title: &'static str,
    category: CommandCategory,
    summary: &'static str,
    keywords: &'static [&'static str],
    safety_tier: SafetyTier,
    palette: CommandPaletteVisibility,
    default_bindings: &[PlatformBinding],
) -> CommandSpec {
    CommandSpec {
        id,
        title,
        category,
        summary,
        keywords,
        safety_tier,
        palette,
        rebindable: true,
        supports_undo: false,
        supports_dry_run: false,
        mcp_exposed: safety_tier != SafetyTier::InteractiveOnly,
        offline_capable: false,
        gpui_action: Some(action_box::<A>),
        gpui_action_name: Some(A::name_for_type()),
        params_schema: None,
        default_bindings: default_bindings.to_vec(),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "declarative command specification builder"
)]
fn param_spec(
    id: &'static str,
    title: &'static str,
    category: CommandCategory,
    summary: &'static str,
    keywords: &'static [&'static str],
    safety_tier: SafetyTier,
    palette: CommandPaletteVisibility,
    schema: Option<fn() -> Value>,
) -> CommandSpec {
    CommandSpec {
        id,
        title,
        category,
        summary,
        keywords,
        safety_tier,
        palette,
        rebindable: false,
        supports_undo: safety_tier == SafetyTier::ReversibleFilesystem,
        supports_dry_run: safety_tier == SafetyTier::ReversibleFilesystem,
        mcp_exposed: safety_tier != SafetyTier::InteractiveOnly,
        offline_capable: false,
        gpui_action: None,
        gpui_action_name: None,
        params_schema: schema,
        default_bindings: Vec::new(),
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "single authoritative command catalog keeps every command definition inspectable in one place"
)]
fn build_specs() -> Vec<CommandSpec> {
    use CommandCategory as Cat;
    use CommandPaletteVisibility::{ContextualOnly, HiddenInternal, Visible};
    use ContextScope as Ctx;
    use PlatformBinding as Bind;
    use SafetyTier::{InteractiveOnly, ReadOnly, ReversibleFilesystem, UiNavigation};

    let mut specs = vec![
        action_spec::<AddFolder>(
            "workspace.add_folder",
            "Add Folder…",
            Cat::Workspace,
            "Open the native folder picker to add folders to the workspace sidebar.",
            &["open folder", "mount", "import", "library"],
            InteractiveOnly,
            Visible,
            &[Bind::any("secondary-o", Ctx::Global)],
        ),
        action_spec::<RemoveFolder>(
            "workspace.remove_folder",
            "Remove Folder from Sidebar",
            Cat::Workspace,
            "Remove the focused top-level folder from the sidebar without deleting files on disk.",
            &["unmount", "close folder", "sidebar"],
            UiNavigation,
            ContextualOnly,
            &[Bind::non_mac("secondary-backspace", Ctx::Explorer)],
        ),
        action_spec::<Refresh>(
            "workspace.refresh",
            "Refresh Folders",
            Cat::Workspace,
            "Rescan every open folder and refresh active Storage views.",
            &["rescan", "reload", "sync"],
            UiNavigation,
            Visible,
            &[Bind::any("secondary-r", Ctx::Global)],
        ),
        action_spec::<ToggleShowIgnored>(
            "workspace.toggle_show_ignored",
            "Toggle Show Ignored Files",
            Cat::Workspace,
            "Show or hide files excluded by .gitignore and ignore rules.",
            &["hidden", "gitignore", "dotfiles"],
            UiNavigation,
            Visible,
            &[Bind::any("secondary-shift-.", Ctx::Global)],
        ),
        action_spec::<ToggleFollowFolder>(
            "workspace.toggle_follow_folder",
            "Toggle Follow Folder",
            Cat::Workspace,
            "Automatically jump to newly created files as they arrive in the active folder.",
            &["watch", "tail", "incoming", "live"],
            UiNavigation,
            Visible,
            &[],
        ),
        param_spec(
            "workspace.open_paths",
            "Open Workspace Paths…",
            Cat::Workspace,
            "Open folders or files in the workspace. MCP calls require paths within already-open folders unless permitted.",
            &["add folder", "open file", "mount"],
            InteractiveOnly,
            HiddenInternal,
            Some(params::json_schema_for::<PathsParam>),
        ),
        param_spec(
            "workspace.remove_folder_path",
            "Remove Specific Folder from Sidebar",
            Cat::Workspace,
            "Remove a named top-level folder root from the sidebar (leaves files untouched on disk).",
            &["unmount", "close root"],
            UiNavigation,
            HiddenInternal,
            Some(params::json_schema_for::<PathParam>),
        ),
        {
            let mut s = param_spec(
                "workspace.get_snapshot",
                "Get Workspace Snapshot",
                Cat::Workspace,
                "Return structured workspace state: open folders, active file, stage view, filter, sort, and selection counts.",
                &["state", "status", "inspect", "folders"],
                ReadOnly,
                HiddenInternal,
                None,
            );
            s.offline_capable = true;
            s
        },
        {
            let mut s = param_spec(
                "workspace.list_folders",
                "List Open Folders",
                Cat::Workspace,
                "List all currently open workspace folder roots and their scan status.",
                &["roots", "directories", "mounts"],
                ReadOnly,
                HiddenInternal,
                None,
            );
            s.offline_capable = true;
            s
        },
        action_spec::<GoBack>(
            "nav.go_back",
            "Go Back",
            Cat::Navigation,
            "Navigate backward in stage history.",
            &["history", "previous"],
            UiNavigation,
            Visible,
            &[
                Bind::mac("cmd-[", Ctx::Global),
                Bind::non_mac("alt-left", Ctx::Global),
            ],
        ),
        action_spec::<GoForward>(
            "nav.go_forward",
            "Go Forward",
            Cat::Navigation,
            "Navigate forward in stage history.",
            &["history", "next"],
            UiNavigation,
            Visible,
            &[
                Bind::mac("cmd-]", Ctx::Global),
                Bind::non_mac("alt-right", Ctx::Global),
            ],
        ),
        action_spec::<NextPane>(
            "nav.next_pane",
            "Focus Next Pane",
            Cat::Navigation,
            "Move keyboard focus forward across Filter, Explorer Tree, and Stage.",
            &["tab", "switch pane", "focus"],
            UiNavigation,
            ContextualOnly,
            &[
                Bind::any("tab", Ctx::Explorer),
                Bind::any("tab", Ctx::Stage),
                Bind::any("tab", Ctx::Gallery),
                Bind::any("tab", Ctx::Storage),
                Bind::any("tab", Ctx::Atlas),
            ],
        ),
        action_spec::<PreviousPane>(
            "nav.previous_pane",
            "Focus Previous Pane",
            Cat::Navigation,
            "Move keyboard focus backward across Stage, Explorer Tree, and Filter.",
            &["shift-tab", "switch pane", "focus"],
            UiNavigation,
            ContextualOnly,
            &[
                Bind::any("shift-tab", Ctx::Explorer),
                Bind::any("shift-tab", Ctx::Stage),
                Bind::any("shift-tab", Ctx::Gallery),
                Bind::any("shift-tab", Ctx::Storage),
                Bind::any("shift-tab", Ctx::Atlas),
            ],
        ),
        action_spec::<FocusExplorer>(
            "nav.focus_explorer",
            "Focus Sidebar Explorer",
            Cat::Navigation,
            "Move keyboard focus to the sidebar file tree.",
            &["tree", "sidebar"],
            UiNavigation,
            Visible,
            &[
                Bind::any("escape", Ctx::Gallery),
                Bind::any("escape", Ctx::Storage),
            ],
        ),
        action_spec::<ExpandAll>(
            "nav.expand_all",
            "Expand All Folders",
            Cat::Navigation,
            "Expand every listed folder in the sidebar tree.",
            &["unfold", "open all", "tree"],
            UiNavigation,
            Visible,
            &[],
        ),
        action_spec::<CollapseAll>(
            "nav.collapse_all",
            "Collapse All Folders",
            Cat::Navigation,
            "Collapse every expanded folder in the sidebar tree.",
            &["fold", "close all", "tree"],
            UiNavigation,
            Visible,
            &[],
        ),
        action_spec::<FocusPrevious>(
            "nav.tree_previous",
            "Tree: Focus Previous Row",
            Cat::Navigation,
            "Move sidebar tree focus one row up.",
            &["up", "row"],
            UiNavigation,
            HiddenInternal,
            &[Bind::any("up", Ctx::Explorer)],
        ),
        action_spec::<FocusNext>(
            "nav.tree_next",
            "Tree: Focus Next Row",
            Cat::Navigation,
            "Move sidebar tree focus one row down.",
            &["down", "row"],
            UiNavigation,
            HiddenInternal,
            &[Bind::any("down", Ctx::Explorer)],
        ),
        action_spec::<FocusFirst>(
            "nav.tree_first",
            "Tree: Focus First Row",
            Cat::Navigation,
            "Move sidebar tree focus to the first visible row.",
            &["home", "top"],
            UiNavigation,
            HiddenInternal,
            &[Bind::any("home", Ctx::Explorer)],
        ),
        action_spec::<FocusLast>(
            "nav.tree_last",
            "Tree: Focus Last Row",
            Cat::Navigation,
            "Move sidebar tree focus to the last visible row.",
            &["end", "bottom"],
            UiNavigation,
            HiddenInternal,
            &[Bind::any("end", Ctx::Explorer)],
        ),
        action_spec::<FocusPreviousPage>(
            "nav.tree_page_up",
            "Tree: Page Up",
            Cat::Navigation,
            "Move sidebar tree focus one page up.",
            &["pageup"],
            UiNavigation,
            HiddenInternal,
            &[Bind::any("pageup", Ctx::Explorer)],
        ),
        action_spec::<FocusNextPage>(
            "nav.tree_page_down",
            "Tree: Page Down",
            Cat::Navigation,
            "Move sidebar tree focus one page down.",
            &["pagedown"],
            UiNavigation,
            HiddenInternal,
            &[Bind::any("pagedown", Ctx::Explorer)],
        ),
        action_spec::<Expand>(
            "nav.tree_expand",
            "Tree: Expand Focused Folder",
            Cat::Navigation,
            "Expand the focused folder or focus its first child.",
            &["right", "open folder"],
            UiNavigation,
            HiddenInternal,
            &[Bind::any("right", Ctx::Explorer)],
        ),
        action_spec::<Collapse>(
            "nav.tree_collapse",
            "Tree: Collapse Focused Folder",
            Cat::Navigation,
            "Collapse the focused folder or jump to its parent.",
            &["left", "close folder"],
            UiNavigation,
            HiddenInternal,
            &[Bind::any("left", Ctx::Explorer)],
        ),
        action_spec::<ShowFile>(
            "nav.tree_open_focused",
            "Tree: Open Focused Item",
            Cat::Navigation,
            "Show the focused file or open the focused folder on the stage.",
            &["enter", "preview"],
            UiNavigation,
            HiddenInternal,
            &[Bind::any("enter", Ctx::Explorer)],
        ),
        action_spec::<NextFile>(
            "nav.stage_next_file",
            "Stage: Next File",
            Cat::Navigation,
            "Step to the next file in the active folder or checked gallery.",
            &["right", "forward", "sibling"],
            UiNavigation,
            ContextualOnly,
            &[
                Bind::any("right", Ctx::Stage),
                Bind::any("right", Ctx::Presentation),
            ],
        ),
        action_spec::<PreviousFile>(
            "nav.stage_previous_file",
            "Stage: Previous File",
            Cat::Navigation,
            "Step to the previous file in the active folder or checked gallery.",
            &["left", "backward", "sibling"],
            UiNavigation,
            ContextualOnly,
            &[
                Bind::any("left", Ctx::Stage),
                Bind::any("left", Ctx::Presentation),
            ],
        ),
        action_spec::<ShowGallery>(
            "nav.stage_back_to_gallery",
            "Stage: Return to Gallery or Explorer",
            Cat::Navigation,
            "Step outward from a file view to its gallery, folder, or sidebar explorer.",
            &["escape", "back"],
            UiNavigation,
            ContextualOnly,
            &[Bind::any("escape", Ctx::Stage)],
        ),
        action_spec::<FocusPreviousTile>(
            "nav.gallery_previous_tile",
            "Gallery: Previous Tile",
            Cat::Navigation,
            "Move gallery focus one tile left.",
            &["left", "tile"],
            UiNavigation,
            HiddenInternal,
            &[Bind::any("left", Ctx::Gallery)],
        ),
        action_spec::<FocusNextTile>(
            "nav.gallery_next_tile",
            "Gallery: Next Tile",
            Cat::Navigation,
            "Move gallery focus one tile right.",
            &["right", "tile"],
            UiNavigation,
            HiddenInternal,
            &[Bind::any("right", Ctx::Gallery)],
        ),
        action_spec::<FocusTileAbove>(
            "nav.gallery_tile_above",
            "Gallery: Tile Above",
            Cat::Navigation,
            "Move gallery focus one row up.",
            &["up", "tile"],
            UiNavigation,
            HiddenInternal,
            &[Bind::any("up", Ctx::Gallery)],
        ),
        action_spec::<FocusTileBelow>(
            "nav.gallery_tile_below",
            "Gallery: Tile Below",
            Cat::Navigation,
            "Move gallery focus one row down.",
            &["down", "tile"],
            UiNavigation,
            HiddenInternal,
            &[Bind::any("down", Ctx::Gallery)],
        ),
        action_spec::<FocusFirstTile>(
            "nav.gallery_first_tile",
            "Gallery: First Tile",
            Cat::Navigation,
            "Move gallery focus to the first tile.",
            &["home", "tile"],
            UiNavigation,
            HiddenInternal,
            &[Bind::any("home", Ctx::Gallery)],
        ),
        action_spec::<FocusLastTile>(
            "nav.gallery_last_tile",
            "Gallery: Last Tile",
            Cat::Navigation,
            "Move gallery focus to the last tile.",
            &["end", "tile"],
            UiNavigation,
            HiddenInternal,
            &[Bind::any("end", Ctx::Gallery)],
        ),
        action_spec::<FocusTilePageUp>(
            "nav.gallery_page_up",
            "Gallery: Page Up",
            Cat::Navigation,
            "Move gallery focus one page up.",
            &["pageup", "tile"],
            UiNavigation,
            HiddenInternal,
            &[Bind::any("pageup", Ctx::Gallery)],
        ),
        action_spec::<FocusTilePageDown>(
            "nav.gallery_page_down",
            "Gallery: Page Down",
            Cat::Navigation,
            "Move gallery focus one page down.",
            &["pagedown", "tile"],
            UiNavigation,
            HiddenInternal,
            &[Bind::any("pagedown", Ctx::Gallery)],
        ),
        action_spec::<OpenTile>(
            "nav.gallery_open_tile",
            "Gallery: Open Focused Tile",
            Cat::Navigation,
            "Open the focused gallery tile or search hit on the stage.",
            &["enter", "open"],
            UiNavigation,
            HiddenInternal,
            &[Bind::any("enter", Ctx::Gallery)],
        ),
        param_spec(
            "nav.open_path",
            "Navigate to File or Folder Path",
            Cat::Navigation,
            "Show a file or folder (within currently open workspace roots) on the stage and reveal it in the sidebar.",
            &["jump", "go to", "preview", "show file"],
            UiNavigation,
            HiddenInternal,
            Some(params::json_schema_for::<PathParam>),
        ),
        param_spec(
            "nav.focus_pane",
            "Focus Specific Pane",
            Cat::Navigation,
            "Move keyboard focus directly to the sidebar filter, tree, or stage pane.",
            &["pane", "focus"],
            UiNavigation,
            HiddenInternal,
            Some(params::json_schema_for::<FocusPaneParam>),
        ),
        param_spec(
            "nav.expand_subtree",
            "Expand Folder Subtree",
            Cat::Navigation,
            "Expand a directory and all its descendants in the sidebar tree.",
            &["unfold", "subtree"],
            UiNavigation,
            HiddenInternal,
            Some(params::json_schema_for::<PathParam>),
        ),
        param_spec(
            "nav.collapse_subtree",
            "Collapse Folder Subtree",
            Cat::Navigation,
            "Collapse a directory and all its descendants in the sidebar tree.",
            &["fold", "subtree"],
            UiNavigation,
            HiddenInternal,
            Some(params::json_schema_for::<PathParam>),
        ),
        action_spec::<ToggleSidebar>(
            "view.toggle_sidebar",
            "Toggle Sidebar",
            Cat::View,
            "Hide or show the left explorer sidebar.",
            &["explorer", "panel", "hide sidebar", "show sidebar", "tsb"],
            UiNavigation,
            Visible,
            &[
                Bind::mac("ctrl-cmd-s", Ctx::Global),
                Bind::non_mac("ctrl-b", Ctx::Global),
            ],
        ),
        action_spec::<ToggleInspector>(
            "view.toggle_inspector",
            "Toggle Inspector",
            Cat::View,
            "Show or hide the metadata Inspector panel for the active file.",
            &["metadata", "exif", "properties", "info"],
            UiNavigation,
            Visible,
            &[Bind::any("secondary-i", Ctx::Global)],
        ),
        action_spec::<ToggleRelated>(
            "view.toggle_related",
            "Toggle Related Neighbor Rail",
            Cat::View,
            "Show or hide the Live Companion Rail of nearest semantic neighbors.",
            &["similar", "companion", "neighbors", "rail"],
            UiNavigation,
            Visible,
            &[Bind::any("secondary-shift-l", Ctx::Global)],
        ),
        action_spec::<FolderGalleryView>(
            "view.folder_gallery",
            "View Folder as Gallery",
            Cat::View,
            "Switch folder browsing layout to Thumbnail Gallery.",
            &["thumbnails", "grid", "layout"],
            UiNavigation,
            Visible,
            &[Bind::any("secondary-1", Ctx::Global)],
        ),
        action_spec::<FolderListView>(
            "view.folder_list",
            "View Folder as List",
            Cat::View,
            "Switch folder browsing layout to sortable columns List.",
            &["columns", "table", "details", "layout"],
            UiNavigation,
            Visible,
            &[Bind::any("secondary-2", Ctx::Global)],
        ),
        action_spec::<FolderStorageView>(
            "view.folder_storage",
            "View Folder as Storage",
            Cat::View,
            "Switch folder browsing layout to disk-true Storage analysis.",
            &["disk usage", "treemap", "duplicates", "space", "layout"],
            UiNavigation,
            Visible,
            &[Bind::any("secondary-3", Ctx::Global)],
        ),
        action_spec::<FolderAtlasView>(
            "view.folder_atlas",
            "View Folder as Semantic Atlas",
            Cat::View,
            "Switch folder browsing layout to the 2D GPU Semantic Atlas.",
            &["map", "embeddings", "umap", "pacmap", "compass", "layout"],
            UiNavigation,
            Visible,
            &[Bind::any("secondary-4", Ctx::Global)],
        ),
        action_spec::<StartPresenting>(
            "view.start_presenting",
            "Start Presentation",
            Cat::View,
            "Enter distraction-free pure-black fullscreen presentation mode.",
            &["slideshow", "fullscreen", "present"],
            UiNavigation,
            Visible,
            &[],
        ),
        action_spec::<Present>(
            "view.present_or_play",
            "Play / Pause or Present",
            Cat::View,
            "Play/pause media on stage, or start presentation for other files and gallery tiles.",
            &["space", "play", "present"],
            UiNavigation,
            HiddenInternal,
            &[
                Bind::any("space", Ctx::Stage),
                Bind::any("space", Ctx::Gallery),
            ],
        ),
        action_spec::<LeavePresentation>(
            "view.leave_presentation",
            "Leave Presentation",
            Cat::View,
            "Exit fullscreen presentation mode back to the originating view.",
            &["escape", "exit fullscreen"],
            UiNavigation,
            ContextualOnly,
            &[Bind::any("escape", Ctx::Presentation)],
        ),
        action_spec::<ZoomIn>(
            "view.zoom_in",
            "Zoom In",
            Cat::View,
            "Zoom in on the active image, PDF, Mermaid diagram, Compare pane, or Atlas.",
            &["magnify", "scale"],
            UiNavigation,
            Visible,
            &[Bind::any("secondary-=", Ctx::Global)],
        ),
        action_spec::<ZoomOut>(
            "view.zoom_out",
            "Zoom Out",
            Cat::View,
            "Zoom out on the active image, PDF, Mermaid diagram, Compare pane, or Atlas.",
            &["shrink", "scale"],
            UiNavigation,
            Visible,
            &[Bind::any("secondary--", Ctx::Global)],
        ),
        action_spec::<ZoomReset>(
            "view.zoom_reset",
            "Zoom to Fit",
            Cat::View,
            "Reset zoom to fit the viewport.",
            &["actual size", "fit", "reset zoom"],
            UiNavigation,
            Visible,
            &[Bind::any("secondary-0", Ctx::Global)],
        ),
        action_spec::<AppearanceSystem>(
            "view.appearance_system",
            "Appearance: System",
            Cat::View,
            "Follow the operating system's light or dark appearance.",
            &["theme", "auto", "os"],
            UiNavigation,
            Visible,
            &[],
        ),
        action_spec::<AppearanceLight>(
            "view.appearance_light",
            "Appearance: Light",
            Cat::View,
            "Switch to the warm-neutral Light theme.",
            &["theme", "bright", "day"],
            UiNavigation,
            Visible,
            &[],
        ),
        action_spec::<AppearanceDark>(
            "view.appearance_dark",
            "Appearance: Dark",
            Cat::View,
            "Switch to the warm-neutral Dark theme.",
            &["theme", "night"],
            UiNavigation,
            Visible,
            &[],
        ),
        action_spec::<ToggleFullScreen>(
            "view.toggle_fullscreen",
            "Toggle Full Screen",
            Cat::View,
            "Toggle native window full-screen mode.",
            &["maximize", "window"],
            UiNavigation,
            Visible,
            &[
                Bind::mac("ctrl-cmd-f", Ctx::Global),
                Bind::non_mac("f11", Ctx::Global),
            ],
        ),
        action_spec::<ToggleWelcomeTips>(
            "view.toggle_welcome_tips",
            "Toggle Quick Tips",
            Cat::View,
            "Show or hide the onboarding Quick Tips card on the empty stage.",
            &["onboarding", "help", "tips"],
            UiNavigation,
            Visible,
            &[],
        ),
        param_spec(
            "view.set_folder_layout",
            "Switch Folder Layout…",
            Cat::View,
            "Set the active folder layout to gallery, list, storage, or atlas.",
            &["gallery", "list", "storage", "atlas", "mode"],
            UiNavigation,
            Visible,
            Some(params::json_schema_for::<FolderLayoutParam>),
        ),
        param_spec(
            "view.set_appearance",
            "Switch Appearance Theme…",
            Cat::View,
            "Set color appearance to system, light, or dark.",
            &["theme", "dark", "light", "system"],
            UiNavigation,
            Visible,
            Some(params::json_schema_for::<AppearanceParam>),
        ),
        param_spec(
            "view.set_tile_size",
            "Set Gallery Tile Size…",
            Cat::View,
            "Set the minimum thumbnail tile width in pixels (120..=320).",
            &["thumbnail", "grid size", "zoom tiles"],
            UiNavigation,
            Visible,
            Some(params::json_schema_for::<TileSizeParam>),
        ),
        param_spec(
            "view.set_tile_crop",
            "Set Gallery Tile Crop…",
            Cat::View,
            "Switch gallery thumbnails between Fit (letterboxed) and Fill (cropped edge-to-edge).",
            &["fit", "fill", "aspect", "thumbnails"],
            UiNavigation,
            Visible,
            Some(params::json_schema_for::<TileCropParam>),
        ),
        action_spec::<FocusFilter>(
            "filter.focus",
            "Find in File or Filter Sidebar",
            Cat::FilterAndSort,
            "Open in-file Find when reading text/table on Stage, otherwise focus the sidebar filter.",
            &["search", "find", "filter"],
            UiNavigation,
            Visible,
            &[
                Bind::any("secondary-f", Ctx::Explorer),
                Bind::any("secondary-f", Ctx::Stage),
                Bind::any("secondary-f", Ctx::Gallery),
                Bind::any("secondary-f", Ctx::Storage),
                Bind::any("secondary-f", Ctx::Atlas),
            ],
        ),
        action_spec::<FocusSidebarFilter>(
            "filter.focus_sidebar",
            "Filter Sidebar…",
            Cat::FilterAndSort,
            "Reveal the sidebar and focus its filename filter input.",
            &["tree filter", "narrow", "filename"],
            UiNavigation,
            Visible,
            &[Bind::any("secondary-alt-f", Ctx::Global)],
        ),
        action_spec::<ClearFilter>(
            "filter.clear",
            "Clear Sidebar Filter",
            Cat::FilterAndSort,
            "Clear the active sidebar filter text and kind filter.",
            &["reset filter", "escape"],
            UiNavigation,
            Visible,
            &[Bind::any("escape", Ctx::Explorer)],
        ),
        action_spec::<CancelFilter>(
            "filter.cancel_input",
            "Cancel Filter or Search Input",
            Cat::FilterAndSort,
            "Clear text in the active filter/search input or return focus to the tree.",
            &["escape"],
            UiNavigation,
            HiddenInternal,
            &[
                Bind::any("escape", Ctx::Filter),
                Bind::any("escape", Ctx::SearchInput),
            ],
        ),
        param_spec(
            "filter.set_query",
            "Set Sidebar Filter Query…",
            Cat::FilterAndSort,
            "Set the sidebar tree filter text (space-separated AND terms, -term to exclude).",
            &["filter", "match", "narrow"],
            UiNavigation,
            Visible,
            Some(params::json_schema_for::<FilterQueryParam>),
        ),
        param_spec(
            "filter.set_kind",
            "Filter Sidebar by File Kind…",
            Cat::FilterAndSort,
            "Filter sidebar and folder views to all, images, audio, video, or text files.",
            &["images", "audio", "video", "text", "kind", "type"],
            UiNavigation,
            Visible,
            Some(params::json_schema_for::<FilterKindParam>),
        ),
        param_spec(
            "sort.set",
            "Sort Files by…",
            Cat::FilterAndSort,
            "Sort sidebar tree and folder views by name, type, or size (ascending or descending).",
            &["order", "name", "size", "type", "ascending", "descending"],
            UiNavigation,
            Visible,
            Some(params::json_schema_for::<SortParam>),
        ),
        action_spec::<ToggleCheck>(
            "selection.toggle_check",
            "Toggle Check on Focused Item",
            Cat::Selection,
            "Check or uncheck the focused tree row or active file on the stage.",
            &["select", "checkbox", "mark"],
            UiNavigation,
            ContextualOnly,
            &[
                Bind::any("space", Ctx::Explorer),
                Bind::any("x", Ctx::Stage),
                Bind::any("x", Ctx::Presentation),
            ],
        ),
        action_spec::<SelectFile>(
            "selection.select_stage_file",
            "Select / Deselect Active File",
            Cat::Selection,
            "Toggle checked selection for the file currently shown on the stage.",
            &["check", "mark"],
            UiNavigation,
            ContextualOnly,
            &[],
        ),
        action_spec::<SelectAllFiles>(
            "selection.select_all",
            "Select All Listed Files",
            Cat::Selection,
            "Check every file currently matched by the sidebar filter.",
            &["check all", "mark all"],
            UiNavigation,
            Visible,
            &[],
        ),
        action_spec::<DeselectAll>(
            "selection.deselect_all",
            "Deselect All Files",
            Cat::Selection,
            "Clear all checked files across open folders.",
            &["uncheck all", "clear selection"],
            UiNavigation,
            Visible,
            &[],
        ),
        action_spec::<CompareSelected>(
            "selection.compare_selected",
            "Compare Selected Files",
            Cat::Selection,
            "Open two to four checked files side by side in Compare view.",
            &["side by side", "diff", "lightbox", "takes"],
            UiNavigation,
            Visible,
            &[Bind::any("secondary-shift-d", Ctx::Global)],
        ),
        param_spec(
            "selection.set_checked",
            "Check or Uncheck Specific Paths",
            Cat::Selection,
            "Programmatically check or uncheck a list of workspace file paths.",
            &["check", "mark", "select files"],
            UiNavigation,
            HiddenInternal,
            Some(params::json_schema_for::<SelectionPathsParam>),
        ),
        param_spec(
            "selection.get_checked",
            "List Checked Files",
            Cat::Selection,
            "Return the canonical paths of currently checked files in gallery order.",
            &["selected", "checked", "gallery"],
            ReadOnly,
            HiddenInternal,
            None,
        ),
        param_spec(
            "compare.open_files",
            "Compare Specific Files Side by Side",
            Cat::Selection,
            "Open 2 to 4 workspace files directly in Compare view.",
            &["side by side", "compare"],
            UiNavigation,
            HiddenInternal,
            Some(params::json_schema_for::<PathsParam>),
        ),
        action_spec::<Reveal>(
            "file.reveal",
            if cfg!(target_os = "macos") {
                "Reveal in Finder"
            } else {
                "Show in File Manager"
            },
            Cat::Organize,
            "Reveal the active or focused file/folder in the operating system's file manager.",
            &["finder", "explorer", "show in folder", "open location"],
            InteractiveOnly,
            Visible,
            &[Bind::any("secondary-shift-r", Ctx::Global)],
        ),
        action_spec::<CopyPath>(
            "file.copy_path",
            "Copy Path",
            Cat::Organize,
            "Copy the canonical path of the focused or staged file/folder to the clipboard.",
            &["clipboard", "filepath", "absolute path"],
            UiNavigation,
            Visible,
            &[Bind::any("secondary-alt-c", Ctx::Global)],
        ),
        {
            let mut s = action_spec::<Copy>(
                "file.copy",
                "Copy Items",
                Cat::Organize,
                "Copy the focused or checked files to the file clipboard.",
                &["clipboard", "duplicate"],
                InteractiveOnly,
                ContextualOnly,
                &[
                    Bind::any("secondary-c", Ctx::Explorer),
                    Bind::any("secondary-c", Ctx::Stage),
                    Bind::any("secondary-c", Ctx::Presentation),
                    Bind::any("secondary-c", Ctx::QuickStage),
                ],
            );
            s.rebindable = false;
            s
        },
        {
            let mut s = action_spec::<SelectAll>(
                "doc.select_all",
                "Select All Text",
                Cat::MediaAndDoc,
                "Select all text in the active input, document, or image Live Text overlay.",
                &["select", "ocr", "live text", "highlight"],
                UiNavigation,
                HiddenInternal,
                &[
                    Bind::any("secondary-a", Ctx::Stage),
                    Bind::any("secondary-a", Ctx::Presentation),
                    Bind::any("secondary-a", Ctx::QuickStage),
                ],
            );
            s.rebindable = false;
            s
        },
        {
            let mut s = action_spec::<Cut>(
                "file.cut",
                "Cut Items",
                Cat::Organize,
                "Mark the focused or checked files as pending cut for move-on-paste.",
                &["move", "clipboard"],
                InteractiveOnly,
                ContextualOnly,
                &[
                    Bind::any("secondary-x", Ctx::Explorer),
                    Bind::any("secondary-x", Ctx::Stage),
                ],
            );
            s.rebindable = false;
            s
        },
        {
            let mut s = action_spec::<Paste>(
                "file.paste",
                "Paste Items",
                Cat::Organize,
                "Copy or move clipboard items into the focused folder.",
                &["transfer", "clipboard"],
                InteractiveOnly,
                ContextualOnly,
                &[
                    Bind::any("secondary-v", Ctx::Explorer),
                    Bind::any("secondary-v", Ctx::Stage),
                ],
            );
            s.rebindable = false;
            s.supports_undo = true;
            s
        },
        {
            let mut s = action_spec::<MoveHere>(
                "file.move_here",
                "Move Item Here",
                Cat::Organize,
                "Move copied clipboard files into the focused folder (macOS Finder idiom).",
                &["paste move", "transfer"],
                InteractiveOnly,
                ContextualOnly,
                &[Bind::mac("alt-cmd-v", Ctx::Explorer)],
            );
            s.supports_undo = true;
            s
        },
        action_spec::<MoveTo>(
            "file.move_to_dialog",
            "Move to Folder…",
            Cat::Organize,
            "Open the semantic Move to… picker with AI-suggested destination folders.",
            &["organize", "filer", "transfer", "smart move"],
            InteractiveOnly,
            Visible,
            &[
                Bind::any("secondary-shift-m", Ctx::Explorer),
                Bind::any("secondary-shift-m", Ctx::Stage),
            ],
        ),
        {
            let mut s = action_spec::<MoveToTrash>(
                "file.move_to_trash",
                "Move to Trash",
                Cat::Organize,
                "Move the focused or checked non-root items to the OS Trash / Recycle Bin (Undoable).",
                &["delete", "remove", "recycle", "trash"],
                ReversibleFilesystem,
                Visible,
                &[
                    Bind::mac("cmd-backspace", Ctx::Explorer),
                    Bind::non_mac("delete", Ctx::Explorer),
                ],
            );
            s.supports_undo = true;
            s.supports_dry_run = true;
            s.params_schema = Some(params::json_schema_for::<PathsParam>);
            s
        },
        action_spec::<RenameItem>(
            "file.rename_interactive",
            "Rename…",
            Cat::Organize,
            "Start inline or dialog rename for the focused or staged file/folder.",
            &["f2", "rename"],
            InteractiveOnly,
            Visible,
            &[Bind::any("f2", Ctx::Explorer), Bind::any("f2", Ctx::Stage)],
        ),
        action_spec::<CancelRename>(
            "file.cancel_rename",
            "Cancel Inline Rename",
            Cat::Organize,
            "Cancel an active inline rename without modifying disk.",
            &["escape"],
            UiNavigation,
            HiddenInternal,
            &[Bind::any("escape", Ctx::InlineRename)],
        ),
        {
            let mut s = action_spec::<NewFolder>(
                "file.new_folder_interactive",
                "New Folder",
                Cat::Organize,
                "Create a new folder inside the active directory and start inline rename.",
                &["mkdir", "create directory"],
                InteractiveOnly,
                Visible,
                &[
                    Bind::any("secondary-shift-n", Ctx::Explorer),
                    Bind::any("secondary-shift-n", Ctx::Stage),
                ],
            );
            s.supports_undo = true;
            s
        },
        {
            let mut s = action_spec::<Undo>(
                "file.undo",
                "Undo Last File Operation",
                Cat::Organize,
                "Reverse the most recent reversible file operation (Trash, Move, Copy, Rename, New Folder).",
                &["revert", "restore"],
                ReversibleFilesystem,
                Visible,
                &[
                    Bind::any("secondary-z", Ctx::Explorer),
                    Bind::any("secondary-z", Ctx::Stage),
                ],
            );
            s.rebindable = false;
            s.params_schema = Some(params::json_schema_for::<UndoParam>);
            s
        },
        param_spec(
            "file.move_paths",
            "Move Paths to Destination",
            Cat::Organize,
            "Move one or more workspace files/folders into a destination directory inside open roots (Undoable; supports dry_run).",
            &["move", "relocate", "organize"],
            ReversibleFilesystem,
            HiddenInternal,
            Some(params::json_schema_for::<TransferParam>),
        ),
        param_spec(
            "file.copy_paths",
            "Copy Paths to Destination",
            Cat::Organize,
            "Copy one or more workspace files/folders into a destination directory inside open roots (Undoable; supports dry_run).",
            &["copy", "duplicate"],
            ReversibleFilesystem,
            HiddenInternal,
            Some(params::json_schema_for::<TransferParam>),
        ),
        param_spec(
            "file.rename_path",
            "Rename Path",
            Cat::Organize,
            "Rename a workspace file or folder to a validated new entry name (Undoable; supports dry_run).",
            &["rename", "mv"],
            ReversibleFilesystem,
            HiddenInternal,
            Some(params::json_schema_for::<RenameParam>),
        ),
        param_spec(
            "file.create_folder",
            "Create Folder at Path",
            Cat::Organize,
            "Create a new directory inside an open workspace folder (Undoable; supports dry_run).",
            &["mkdir", "new folder"],
            ReversibleFilesystem,
            HiddenInternal,
            Some(params::json_schema_for::<NewFolderParam>),
        ),
        action_spec::<OpenSearch>(
            "search.open",
            "Open Hybrid Search",
            Cat::Search,
            "Open full-width hybrid filename, FTS5, and semantic multimodal Stage Search.",
            &["find", "semantic", "fts", "global search"],
            UiNavigation,
            Visible,
            &[
                Bind::any("secondary-k", Ctx::Global),
                Bind::any("secondary-shift-f", Ctx::Global),
            ],
        ),
        {
            let mut s = param_spec(
                "search.query",
                "Run Hybrid / Semantic / Exact Search",
                Cat::Search,
                "Query indexed workspace folders using hybrid, semantic, or exact FTS5 retrieval (works live and offline).",
                &["hybrid", "semantic", "fts5", "find files", "multimodal"],
                ReadOnly,
                HiddenInternal,
                Some(params::json_schema_for::<SearchQueryParam>),
            );
            s.offline_capable = true;
            s
        },
        {
            let mut s = param_spec(
                "search.find_similar",
                "Find Similar Files",
                Cat::Search,
                "Cross-modal similarity retrieval seeded by positive/negative example files and optional text steering.",
                &["similar", "more like this", "rocchio", "cross-modal"],
                ReadOnly,
                Visible,
                Some(params::json_schema_for::<FindSimilarParam>),
            );
            s.offline_capable = true;
            s
        },
        {
            let mut s = param_spec(
                "search.get_related",
                "Get Related Semantic Neighbors",
                Cat::Search,
                "Return the nearest cross-modal semantic neighbors for a file (or the currently staged file).",
                &["neighbors", "companion", "similar"],
                ReadOnly,
                HiddenInternal,
                Some(params::json_schema_for::<RelatedParam>),
            );
            s.offline_capable = true;
            s
        },
        {
            let mut s = param_spec(
                "search.list_smart_views",
                "List Pinned Smart Views",
                Cat::Search,
                "List all saved semantic Smart Views in the workspace.",
                &["smart views", "saved searches", "pinned"],
                ReadOnly,
                HiddenInternal,
                None,
            );
            s.offline_capable = true;
            s
        },
        param_spec(
            "search.open_smart_view",
            "Open Smart View…",
            Cat::Search,
            "Activate a pinned Smart View by ID or name in Stage Search.",
            &["smart view", "saved search"],
            UiNavigation,
            Visible,
            Some(params::json_schema_for::<IdOrNameParam>),
        ),
        param_spec(
            "search.save_smart_view",
            "Save Smart View",
            Cat::Search,
            "Pin a new semantic Smart View to the sidebar.",
            &["pin search", "create smart view"],
            UiNavigation,
            HiddenInternal,
            Some(params::json_schema_for::<SaveSmartViewParam>),
        ),
        param_spec(
            "search.delete_smart_view",
            "Delete Smart View",
            Cat::Search,
            "Remove a pinned Smart View by ID or name.",
            &["unpin", "remove smart view"],
            UiNavigation,
            HiddenInternal,
            Some(params::json_schema_for::<IdOrNameParam>),
        ),
        {
            let mut s = param_spec(
                "search.list_concepts",
                "List Personal Concepts",
                Cat::Search,
                "List all trained few-shot Personal Concepts and their example counts.",
                &["concepts", "probes", "classifiers"],
                ReadOnly,
                HiddenInternal,
                None,
            );
            s.offline_capable = true;
            s
        },
        param_spec(
            "search.open_concept",
            "Open Personal Concept…",
            Cat::Search,
            "Activate a saved Personal Concept in Stage Search.",
            &["concept", "linear probe"],
            UiNavigation,
            Visible,
            Some(params::json_schema_for::<IdOrNameParam>),
        ),
        param_spec(
            "search.delete_concept",
            "Delete Personal Concept",
            Cat::Search,
            "Delete a saved Personal Concept by ID or name.",
            &["remove concept"],
            UiNavigation,
            HiddenInternal,
            Some(params::json_schema_for::<IdOrNameParam>),
        ),
        action_spec::<AtlasDismiss>(
            "atlas.dismiss",
            "Atlas: Dismiss Lasso or Inspector",
            Cat::Atlas,
            "Clear an active Atlas lasso, close its inspector, or focus the sidebar explorer.",
            &["escape", "clear lasso"],
            UiNavigation,
            ContextualOnly,
            &[Bind::any("escape", Ctx::Atlas)],
        ),
        param_spec(
            "atlas.open_compass",
            "Atlas: Open Concept Compass",
            Cat::Atlas,
            "Switch the Semantic Atlas into Concept Compass mode and focus the axis controls.",
            &["compass", "axes", "poles", "controls", "semantic map"],
            UiNavigation,
            Visible,
            None,
        ),
        param_spec(
            "atlas.set_compass_axes",
            "Atlas: Set Compass Axes…",
            Cat::Atlas,
            "Project the Semantic Atlas along named X (and optional Y) concept poles.",
            &["compass", "axes", "poles", "project", "semantic map"],
            UiNavigation,
            Visible,
            Some(params::json_schema_for::<CompassAxesParam>),
        ),
        param_spec(
            "atlas.clear_compass",
            "Atlas: Clear Compass Axes",
            Cat::Atlas,
            "Return the Semantic Atlas from Compass projection back to its 2D PaCMAP layout.",
            &["reset axes", "pacmap"],
            UiNavigation,
            Visible,
            None,
        ),
        action_spec::<StorageFocusPrevious>(
            "storage.focus_previous",
            "Storage: Focus Previous Row",
            Cat::Storage,
            "Move focus one row up in the active Storage list.",
            &["up"],
            UiNavigation,
            HiddenInternal,
            &[Bind::any("up", Ctx::Storage)],
        ),
        action_spec::<StorageFocusNext>(
            "storage.focus_next",
            "Storage: Focus Next Row",
            Cat::Storage,
            "Move focus one row down in the active Storage list.",
            &["down"],
            UiNavigation,
            HiddenInternal,
            &[Bind::any("down", Ctx::Storage)],
        ),
        action_spec::<StorageFocusFirst>(
            "storage.focus_first",
            "Storage: Focus First Row",
            Cat::Storage,
            "Move focus to the first row in the active Storage list.",
            &["home"],
            UiNavigation,
            HiddenInternal,
            &[Bind::any("home", Ctx::Storage)],
        ),
        action_spec::<StorageFocusLast>(
            "storage.focus_last",
            "Storage: Focus Last Row",
            Cat::Storage,
            "Move focus to the last row in the active Storage list.",
            &["end"],
            UiNavigation,
            HiddenInternal,
            &[Bind::any("end", Ctx::Storage)],
        ),
        action_spec::<StorageFocusPageUp>(
            "storage.focus_page_up",
            "Storage: Page Up",
            Cat::Storage,
            "Move focus one page up in the active Storage list.",
            &["pageup"],
            UiNavigation,
            HiddenInternal,
            &[Bind::any("pageup", Ctx::Storage)],
        ),
        action_spec::<StorageFocusPageDown>(
            "storage.focus_page_down",
            "Storage: Page Down",
            Cat::Storage,
            "Move focus one page down in the active Storage list.",
            &["pagedown"],
            UiNavigation,
            HiddenInternal,
            &[Bind::any("pagedown", Ctx::Storage)],
        ),
        action_spec::<StorageOpenFocused>(
            "storage.open_focused",
            "Storage: Open Focused Entry",
            Cat::Storage,
            "Drill into the focused directory, open the focused file, or filter by extension.",
            &["enter", "drill"],
            UiNavigation,
            HiddenInternal,
            &[Bind::any("enter", Ctx::Storage)],
        ),
        action_spec::<StorageParentFolder>(
            "storage.parent_folder",
            "Storage: Parent Folder",
            Cat::Storage,
            "Navigate up one directory level in Storage analysis.",
            &["up folder", "backspace"],
            UiNavigation,
            ContextualOnly,
            &[
                Bind::any("backspace", Ctx::Storage),
                Bind::mac("cmd-up", Ctx::Storage),
                Bind::non_mac("alt-up", Ctx::Storage),
            ],
        ),
        param_spec(
            "storage.switch_tab",
            "Storage: Switch Tab…",
            Cat::Storage,
            "Switch Storage view between Charts, Extensions, Top Files, Duplicates, and Compare.",
            &["charts", "extensions", "top files", "duplicates", "compare"],
            UiNavigation,
            Visible,
            Some(params::json_schema_for::<StorageTabParam>),
        ),
        param_spec(
            "storage.set_chart_type",
            "Storage: Set Chart Type…",
            Cat::Storage,
            "Switch Storage chart visualization between Treemap, Pie, and Bar.",
            &["treemap", "pie", "bar", "chart"],
            UiNavigation,
            Visible,
            Some(params::json_schema_for::<StorageChartParam>),
        ),
        {
            let mut s = param_spec(
                "storage.analyze_folder",
                "Storage: Summarize Folder Disk Usage",
                Cat::Storage,
                "Compute disk-true storage breakdown (logical/allocated bytes, top extensions, largest files) for an open folder.",
                &["disk usage", "size", "breakdown", "space"],
                ReadOnly,
                HiddenInternal,
                Some(params::json_schema_for::<OptionalPathParam>),
            );
            s.offline_capable = true;
            s
        },
        {
            let mut s = param_spec(
                "storage.compare_folders",
                "Storage: Semantic Folder Drift Compare",
                Cat::Storage,
                "Compare two indexed folders semantically to report shared themes, unique clusters, and drift.",
                &["diff", "drift", "folder compare"],
                ReadOnly,
                HiddenInternal,
                Some(params::json_schema_for::<CompareFoldersParam>),
            );
            s.offline_capable = true;
            s
        },
        action_spec::<FindInFile>(
            "doc.find_in_file",
            "Find in File…",
            Cat::MediaAndDoc,
            "Open the floating in-file Find bar on text, code, Markdown, or CSV/TSV files.",
            &["search document", "text find"],
            UiNavigation,
            Visible,
            &[
                Bind::any("secondary-f", Ctx::StageFind),
                Bind::any("secondary-f", Ctx::QuickStage),
            ],
        ),
        action_spec::<FindNext>(
            "doc.find_next",
            "Find: Next Match",
            Cat::MediaAndDoc,
            "Jump to the next match in the active in-file Find bar.",
            &["enter", "match"],
            UiNavigation,
            HiddenInternal,
            &[Bind::any("enter", Ctx::StageFind)],
        ),
        action_spec::<FindPrevious>(
            "doc.find_previous",
            "Find: Previous Match",
            Cat::MediaAndDoc,
            "Jump to the previous match in the active in-file Find bar.",
            &["shift-enter", "match"],
            UiNavigation,
            HiddenInternal,
            &[Bind::any("shift-enter", Ctx::StageFind)],
        ),
        action_spec::<CloseFind>(
            "doc.close_find",
            "Find: Close Bar",
            Cat::MediaAndDoc,
            "Close the in-file Find bar and restore Stage focus.",
            &["escape"],
            UiNavigation,
            HiddenInternal,
            &[Bind::any("escape", Ctx::StageFind)],
        ),
        action_spec::<ToggleTable>(
            "doc.toggle_table_or_source",
            "Toggle Table / Diagram Source",
            Cat::MediaAndDoc,
            "Switch a CSV/TSV file between Table and plain text, or a Mermaid file between Diagram and Source.",
            &["csv", "tsv", "mermaid", "source", "raw"],
            UiNavigation,
            Visible,
            &[
                Bind::any("t", Ctx::Stage),
                Bind::any("t", Ctx::Presentation),
                Bind::any("t", Ctx::QuickStage),
            ],
        ),
        action_spec::<ToggleAudioLoop>(
            "media.toggle_loop",
            "Toggle Media Loop",
            Cat::MediaAndDoc,
            "Toggle loop playback in the active audio or video player.",
            &["repeat", "audio", "video"],
            UiNavigation,
            Visible,
            &[Bind::any("l", Ctx::Stage), Bind::any("l", Ctx::QuickStage)],
        ),
        action_spec::<ToggleAudioMute>(
            "media.toggle_mute",
            "Toggle Media Mute",
            Cat::MediaAndDoc,
            "Mute or unmute playback in the active audio or video player.",
            &["silence", "volume", "audio", "video"],
            UiNavigation,
            Visible,
            &[Bind::any("m", Ctx::Stage), Bind::any("m", Ctx::QuickStage)],
        ),
        action_spec::<ScrollUp>(
            "doc.scroll_up",
            "Stage: Scroll Up",
            Cat::MediaAndDoc,
            "Scroll the active text document or PDF up by one step.",
            &["up"],
            UiNavigation,
            HiddenInternal,
            &[Bind::any("up", Ctx::Stage)],
        ),
        action_spec::<ScrollDown>(
            "doc.scroll_down",
            "Stage: Scroll Down",
            Cat::MediaAndDoc,
            "Scroll the active text document or PDF down by one step.",
            &["down"],
            UiNavigation,
            HiddenInternal,
            &[Bind::any("down", Ctx::Stage)],
        ),
        action_spec::<ScrollPageUp>(
            "doc.scroll_page_up",
            "Stage: Scroll Page Up",
            Cat::MediaAndDoc,
            "Scroll the active text document or PDF up by one screen.",
            &["pageup"],
            UiNavigation,
            HiddenInternal,
            &[Bind::any("pageup", Ctx::Stage)],
        ),
        action_spec::<ScrollPageDown>(
            "doc.scroll_page_down",
            "Stage: Scroll Page Down",
            Cat::MediaAndDoc,
            "Scroll the active text document or PDF down by one screen.",
            &["pagedown"],
            UiNavigation,
            HiddenInternal,
            &[Bind::any("pagedown", Ctx::Stage)],
        ),
        action_spec::<ScrollToTop>(
            "doc.scroll_to_top",
            "Stage: Scroll to Top",
            Cat::MediaAndDoc,
            "Scroll to the beginning of the active text document or PDF.",
            &["home"],
            UiNavigation,
            HiddenInternal,
            &[Bind::any("home", Ctx::Stage)],
        ),
        action_spec::<ScrollToBottom>(
            "doc.scroll_to_bottom",
            "Stage: Scroll to Bottom",
            Cat::MediaAndDoc,
            "Scroll to the end of the active text document or PDF.",
            &["end"],
            UiNavigation,
            HiddenInternal,
            &[Bind::any("end", Ctx::Stage)],
        ),
        param_spec(
            "media.seek",
            "Seek Media to Timestamp",
            Cat::MediaAndDoc,
            "Seek the active audio or video player to a millisecond timestamp.",
            &["timestamp", "scrub", "audio", "video"],
            UiNavigation,
            HiddenInternal,
            Some(params::json_schema_for::<SeekParam>),
        ),
        param_spec(
            "media.stop",
            "Stop Media Playback",
            Cat::MediaAndDoc,
            "Stop active audio or video playback on the stage.",
            &["pause", "halt", "silence"],
            UiNavigation,
            Visible,
            None,
        ),
        param_spec(
            "media.toggle_auto_audition",
            "Toggle Audio Auto-Audition",
            Cat::MediaAndDoc,
            "Toggle automatic playback when stepping onto an audio sample.",
            &["autoplay", "sample", "audition"],
            UiNavigation,
            Visible,
            None,
        ),
        param_spec(
            "doc.find_text",
            "Find Text in Active Document",
            Cat::MediaAndDoc,
            "Open the in-file Find bar with a specific query string on the staged document.",
            &["search text", "highlight"],
            UiNavigation,
            HiddenInternal,
            Some(params::json_schema_for::<FindTextParam>),
        ),
        {
            let mut s = param_spec(
                "inspector.get_metadata",
                "Read File Metadata",
                Cat::MediaAndDoc,
                "Extract structured metadata (dimensions, EXIF, codecs, sample rate, duration, AI prompt tags) for a workspace file.",
                &["exif", "properties", "codec", "info", "tags"],
                ReadOnly,
                HiddenInternal,
                Some(params::json_schema_for::<OptionalPathParam>),
            );
            s.offline_capable = true;
            s
        },
        action_spec::<ManageContentSearch>(
            "index.open_settings",
            "Index Settings…",
            Cat::IndexAndAi,
            "Open the Index & Model Settings dialog for model profiles, folder policies, and indexing issues.",
            &[
                "models",
                "embeddinggemma",
                "llama",
                "content search",
                "diagnostics",
            ],
            UiNavigation,
            Visible,
            &[],
        ),
        {
            let mut s = param_spec(
                "index.get_status",
                "Get Index & Model Status",
                Cat::IndexAndAi,
                "Report model installation status, active profile/compute mode, and per-folder index counts & staleness.",
                &["models", "embeddings", "indexed", "health"],
                ReadOnly,
                HiddenInternal,
                None,
            );
            s.offline_capable = true;
            s
        },
        param_spec(
            "index.toggle_pause",
            "Pause or Resume Automatic Indexing",
            Cat::IndexAndAi,
            "Toggle automatic background indexing between Automatic and On-Demand.",
            &["pause", "resume", "indexing"],
            UiNavigation,
            Visible,
            None,
        ),
        param_spec(
            "index.reindex_folder",
            "Re-index Folder",
            Cat::IndexAndAi,
            "Queue an open workspace folder for immediate semantic & full-text re-indexing.",
            &["rebuild index", "scan"],
            UiNavigation,
            HiddenInternal,
            Some(params::json_schema_for::<PathParam>),
        ),
        param_spec(
            "index.set_folder_policy",
            "Configure Folder Index Policy",
            Cat::IndexAndAi,
            "Enable/disable indexing or toggle modality filters (images, audio, video, text) for a workspace root.",
            &["policy", "modalities", "scope"],
            UiNavigation,
            HiddenInternal,
            Some(params::json_schema_for::<FolderPolicyParam>),
        ),
        param_spec(
            "index.set_subfolder_excluded",
            "Exclude or Include Subfolder in Index",
            Cat::IndexAndAi,
            "Exclude or re-include a relative subfolder path within an indexed workspace root.",
            &["exclude", "ignore", "subfolder"],
            UiNavigation,
            HiddenInternal,
            Some(params::json_schema_for::<SubfolderPolicyParam>),
        ),
        {
            let mut s = param_spec(
                "index.list_issues",
                "List Indexing Issues",
                Cat::IndexAndAi,
                "List files that failed or were skipped during indexing along with reasons.",
                &["errors", "failed", "warnings", "diagnostics"],
                ReadOnly,
                HiddenInternal,
                Some(params::json_schema_for::<OptionalPathParam>),
            );
            s.offline_capable = true;
            s
        },
        param_spec(
            "index.retry_issues",
            "Retry Indexing Issues for Folder",
            Cat::IndexAndAi,
            "Clear recorded indexing failures for an open root and re-queue those files.",
            &["retry", "repair"],
            UiNavigation,
            HiddenInternal,
            Some(params::json_schema_for::<PathParam>),
        ),
        {
            let mut s = action_spec::<OpenCommandPalette>(
                "palette.open",
                "Open Command Palette…",
                Cat::System,
                "Open the searchable Command Palette to run any command, jump to views, or change settings.",
                &["commands", "actions", "run", "control center"],
                UiNavigation,
                Visible,
                &[
                    Bind::any("secondary-shift-p", Ctx::Global),
                    Bind::any("f1", Ctx::Global),
                ],
            );
            s.params_schema = Some(params::json_schema_for::<OpenPaletteParam>);
            s
        },
        action_spec::<OpenQuickOpen>(
            "palette.open_files",
            "Quick Open File, Smart View, or Concept…",
            Cat::System,
            "Open the Command Palette in Quick Open mode to jump directly to any file, Smart View, or Concept.",
            &["go to file", "jump", "find file", "quick open"],
            UiNavigation,
            Visible,
            &[Bind::any("secondary-p", Ctx::Global)],
        ),
        action_spec::<OpenKeyboardShortcuts>(
            "shortcuts.open_manager",
            "Keyboard Shortcuts…",
            Cat::System,
            "Open the integrated Keyboard Shortcuts Manager to search, record, rebind, or reset shortcuts.",
            &["keybindings", "hotkeys", "keymap", "rebind", "cheat sheet"],
            UiNavigation,
            Visible,
            &[Bind::any("secondary-/", Ctx::Global)],
        ),
        action_spec::<OpenMcpControlCenter>(
            "mcp.open_control_center",
            "MCP Server & Agent Control Center…",
            Cat::System,
            "Open the local MCP Server control panel to enable/disable access, choose policy tier, inspect audit log, or copy client config.",
            &[
                "mcp",
                "agent",
                "model context protocol",
                "server",
                "claude",
                "api",
            ],
            UiNavigation,
            Visible,
            &[],
        ),
        {
            let mut s = param_spec(
                "shortcuts.list",
                "List Keyboard Shortcuts",
                Cat::System,
                "Return all effective keyboard shortcuts, default bindings, user overrides, and detected conflicts.",
                &["keymap", "bindings", "hotkeys"],
                ReadOnly,
                HiddenInternal,
                None,
            );
            s.offline_capable = true;
            s
        },
        param_spec(
            "shortcuts.rebind",
            "Rebind or Unbind Keyboard Shortcut",
            Cat::System,
            "Customize a command's keybinding (or unbind with keys=null) with live conflict checking and atomic keymap.json persistence.",
            &["keymap", "hotkey", "customize"],
            UiNavigation,
            HiddenInternal,
            Some(params::json_schema_for::<RebindShortcutParam>),
        ),
        param_spec(
            "shortcuts.reset",
            "Reset Keyboard Shortcuts to Defaults",
            Cat::System,
            "Reset one command's shortcut override (or all overrides when command_id is omitted) back to built-in defaults.",
            &["restore defaults", "keymap"],
            UiNavigation,
            Visible,
            Some(params::json_schema_for::<ResetShortcutParam>),
        ),
        {
            let mut s = param_spec(
                "mcp.get_status",
                "Get MCP Server Status",
                Cat::System,
                "Return MCP server status, transport mode, access policy tier, bound loopback port, and recent agent audit entries.",
                &["mcp", "server", "agent", "audit"],
                ReadOnly,
                HiddenInternal,
                None,
            );
            s.offline_capable = true;
            s
        },
        action_spec::<About>(
            "app.about",
            "About Strikebrain Viewer",
            Cat::System,
            "Display application name and version.",
            &["version", "info"],
            InteractiveOnly,
            Visible,
            &[],
        ),
        action_spec::<CheckForUpdates>(
            "app.check_for_updates",
            "Check for Updates…",
            Cat::System,
            "Check GitHub releases immediately for a newer signed version.",
            &["update", "release"],
            UiNavigation,
            Visible,
            &[],
        ),
        action_spec::<ToggleCheckAutomatically>(
            "app.toggle_check_updates_automatically",
            "Toggle Automatic Update Checks",
            Cat::System,
            "Enable or disable daily automatic update checks.",
            &["auto update"],
            UiNavigation,
            Visible,
            &[],
        ),
        action_spec::<ShowUpdate>(
            "app.show_update",
            "Show Available Update…",
            Cat::System,
            "Open the release notes dialog for a ready, verified update.",
            &["release notes", "update"],
            InteractiveOnly,
            ContextualOnly,
            &[],
        ),
        action_spec::<InstallUpdate>(
            "app.install_update",
            "Install Update",
            Cat::System,
            "Install a verified offered update (interactive user confirmation required).",
            &["upgrade", "restart"],
            InteractiveOnly,
            HiddenInternal,
            &[],
        ),
        action_spec::<Minimize>(
            "window.minimize",
            "Minimize Window",
            Cat::System,
            "Minimize the active application window.",
            &["hide window"],
            UiNavigation,
            Visible,
            &[Bind::mac("cmd-m", Ctx::Global)],
        ),
        action_spec::<Zoom>(
            "window.zoom",
            "Zoom Window",
            Cat::System,
            "Zoom or restore the active window bounds.",
            &["maximize"],
            UiNavigation,
            Visible,
            &[],
        ),
        action_spec::<Hide>(
            "app.hide",
            "Hide Strikebrain Viewer",
            Cat::System,
            "Hide the application (macOS).",
            &["minimize"],
            InteractiveOnly,
            HiddenInternal,
            &[Bind::mac("cmd-h", Ctx::Global)],
        ),
        action_spec::<HideOthers>(
            "app.hide_others",
            "Hide Other Applications",
            Cat::System,
            "Hide every other application (macOS).",
            &["focus"],
            InteractiveOnly,
            HiddenInternal,
            &[Bind::mac("alt-cmd-h", Ctx::Global)],
        ),
        action_spec::<ShowAll>(
            "app.show_all",
            "Show All Applications",
            Cat::System,
            "Unhide all hidden applications (macOS).",
            &["unhide"],
            InteractiveOnly,
            HiddenInternal,
            &[],
        ),
        action_spec::<CloseWindow>(
            "window.close",
            "Close Window",
            Cat::System,
            "Close the active window (respects in-flight file operations).",
            &["quit", "exit"],
            InteractiveOnly,
            Visible,
            &[Bind::any("secondary-w", Ctx::Global)],
        ),
        action_spec::<CloseQuickView>(
            "quick.close",
            "Close Quick View",
            Cat::System,
            "Close a compact single-file Quick View window.",
            &["space"],
            UiNavigation,
            HiddenInternal,
            &[Bind::any("space", Ctx::QuickStage)],
        ),
        action_spec::<DismissQuickView>(
            "quick.dismiss",
            "Dismiss Quick View or Clear Selection",
            Cat::System,
            "Clear an active Live Text selection in Quick View, or close the Quick View window.",
            &["escape", "close"],
            UiNavigation,
            HiddenInternal,
            &[Bind::any("escape", Ctx::QuickStage)],
        ),
        action_spec::<OpenInFullWindow>(
            "quick.open_in_full_window",
            "Open in Full Window",
            Cat::System,
            "Promote a compact Quick View file into the full workspace window.",
            &["enter", "workspace"],
            UiNavigation,
            ContextualOnly,
            &[Bind::any("enter", Ctx::QuickStage)],
        ),
        action_spec::<Quit>(
            "app.quit",
            "Quit Strikebrain Viewer",
            Cat::System,
            "Quit the application gracefully (waits for in-flight file operations).",
            &["exit"],
            InteractiveOnly,
            Visible,
            &[Bind::any("secondary-q", Ctx::Global)],
        ),
    ];

    debug_assert_unique(&specs);
    specs.shrink_to_fit();
    specs
}

fn debug_assert_unique(specs: &[CommandSpec]) {
    let mut ids = HashSet::with_capacity(specs.len());
    for spec in specs {
        let inserted = ids.insert(spec.id);
        debug_assert!(inserted, "duplicate command id: {}", spec.id);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use gpui_kit::{is_no_action, is_unbind};

    use super::{CommandRegistry, SafetyTier};
    use crate::keys;

    #[test]
    fn every_command_id_and_gpui_action_is_unique() {
        let reg = CommandRegistry::global();
        let mut ids = HashSet::new();
        let mut actions = HashSet::new();
        for spec in reg.all() {
            assert!(ids.insert(spec.id), "duplicate id {}", spec.id);
            if let Some(action_name) = spec.gpui_action_name {
                assert!(
                    actions.insert(action_name),
                    "duplicate gpui action {action_name}"
                );
                let built = spec.build_gpui_action().expect("action factory");
                assert_eq!(built.name(), action_name);
            }
            if let Some(schema_fn) = spec.params_schema {
                let schema = schema_fn();
                assert!(schema.is_object(), "schema for {} must be object", spec.id);
            }
        }
        assert!(reg.all().len() >= 130, "expected full command catalog");
    }

    #[test]
    fn every_bound_action_in_keys_is_registered_in_command_registry() {
        let reg = CommandRegistry::global();
        let mut missing = Vec::new();
        for binding in keys::bindings() {
            let action = binding.action();
            if is_no_action(action) || is_unbind(action) {
                continue;
            }
            if !reg
                .all()
                .iter()
                .any(|s| s.gpui_action_name == Some(action.name()))
            {
                missing.push(action.name().to_owned());
            }
        }
        missing.sort();
        missing.dedup();
        assert!(
            missing.is_empty(),
            "actions bound in keys::bindings() missing from CommandRegistry: {missing:?}"
        );
    }

    #[test]
    fn interactive_only_commands_are_never_mcp_exposed() {
        for spec in CommandRegistry::global().all() {
            if spec.safety_tier == SafetyTier::InteractiveOnly {
                assert!(
                    !spec.mcp_exposed,
                    "{} is InteractiveOnly but marked mcp_exposed",
                    spec.id
                );
            }
        }
        for id in [
            "file.copy",
            "file.cut",
            "file.paste",
            "file.move_here",
            "file.new_folder_interactive",
        ] {
            let spec = CommandRegistry::global().get(id).expect("registered");
            assert_eq!(spec.safety_tier, SafetyTier::InteractiveOnly);
            assert!(!spec.mcp_exposed);
        }
    }
}

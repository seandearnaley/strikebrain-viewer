use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use explorer::{
    Check, Direction, KindFilter, SizeMetric, Sort, SortKey, StorageFilter, Tree, scan_storage,
};
use gpui_kit::{App, Context, Window};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::frecency::FrecencyState;
use super::keymap::{KeymapState, RebindError};
use super::palette::PaletteMode;
use super::params::{
    AppearanceArg, AppearanceParam, CompareFoldersParam, CompassAxesParam, ConflictPolicyArg,
    FilterKindParam, FilterQueryParam, FindSimilarParam, FindTextParam, FocusPaneParam,
    FolderLayoutArg, FolderLayoutParam, FolderPolicyParam, IdOrNameParam, IndexingResourcesArg,
    IndexingResourcesParam, KindArg, NewFolderParam, OpenPaletteParam, OptionalPathParam,
    PaletteModeArg, PathParam, PathsParam, RebindShortcutParam, RelatedParam, RenameParam,
    ResetShortcutParam, SaveSmartViewParam, SearchModeArg, SearchQueryParam, SeekParam,
    SelectionPathsParam, SensitivityArg, SortDirectionArg, SortKeyArg, SortParam,
    StorageChartParam, StorageTabArg, StorageTabParam, SubfolderPolicyParam, TileCropArg,
    TileCropParam, TileSizeParam, TransferParam, UndoParam,
};
use super::registry::{CommandRegistry, CommandSpec, SafetyTier};
use crate::app::AppView;
use crate::file_ops::{self, ConflictPolicy, UndoId};
use crate::metadata::{self, FileMetadata, MediaDetail};
use crate::persist::{Saved, SavedSeed, SavedSmartView};
use crate::search::cli::{CliSearchArgs, execute_cli_search};
use crate::search::{
    self, FolderIndexPolicy, MediaKind, SearchMode, SeedPolarity, SeedTerm, Sensitivity,
};
use crate::state::{FolderLayout, TileCrop};
use crate::theme::Appearance;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CommandCaller {
    Ui,
    Mcp { max_tier: SafetyTier, dry_run: bool },
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct CommandOutcome {
    pub(crate) ok: bool,
    pub(crate) command_id: String,
    pub(crate) dry_run: bool,
    pub(crate) result: Value,
    pub(crate) state_delta: Value,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) warnings: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CommandError {
    NotFound(String),
    PermissionDenied(String),
    Unavailable(String),
    InvalidParams(String),
    SecurityViolation(String),
    ExecutionFailed(String),
}

impl std::fmt::Display for CommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(m)
            | Self::PermissionDenied(m)
            | Self::Unavailable(m)
            | Self::InvalidParams(m)
            | Self::SecurityViolation(m)
            | Self::ExecutionFailed(m) => f.write_str(m),
        }
    }
}

impl CommandError {
    #[must_use]
    pub(crate) const fn code(&self) -> &'static str {
        match self {
            Self::NotFound(_) => "not_found",
            Self::PermissionDenied(_) => "permission_denied",
            Self::Unavailable(_) => "unavailable",
            Self::InvalidParams(_) => "invalid_params",
            Self::SecurityViolation(_) => "security_violation",
            Self::ExecutionFailed(_) => "execution_failed",
        }
    }
}

impl From<RebindError> for CommandError {
    fn from(err: RebindError) -> Self {
        match err {
            RebindError::NotSaved(_) => Self::ExecutionFailed(err.to_string()),
            _ => Self::InvalidParams(err.to_string()),
        }
    }
}

fn parse_params<T: for<'de> Deserialize<'de>>(params: Value) -> Result<T, CommandError> {
    let normalized = if params.is_null() { json!({}) } else { params };
    serde_json::from_value(normalized).map_err(|err| CommandError::InvalidParams(err.to_string()))
}

const fn map_kind(arg: KindArg) -> KindFilter {
    match arg {
        KindArg::All => KindFilter::All,
        KindArg::Images => KindFilter::Images,
        KindArg::Audio => KindFilter::Audio,
        KindArg::Video => KindFilter::Video,
        KindArg::Text => KindFilter::Text,
    }
}

const fn map_search_mode(arg: SearchModeArg) -> SearchMode {
    match arg {
        SearchModeArg::Hybrid => SearchMode::Hybrid,
        SearchModeArg::Semantic => SearchMode::Semantic,
        SearchModeArg::Exact => SearchMode::Exact,
    }
}

const fn map_sensitivity(arg: SensitivityArg) -> Sensitivity {
    match arg {
        SensitivityArg::Broad => Sensitivity::Broad,
        SensitivityArg::Balanced => Sensitivity::Balanced,
        SensitivityArg::Strict => Sensitivity::Strict,
    }
}

const fn map_conflict_policy(arg: ConflictPolicyArg) -> ConflictPolicy {
    match arg {
        ConflictPolicyArg::Fail => ConflictPolicy::Fail,
        ConflictPolicyArg::Skip => ConflictPolicy::Skip,
        ConflictPolicyArg::KeepBoth => ConflictPolicy::KeepBoth,
        ConflictPolicyArg::Replace => ConflictPolicy::Replace,
    }
}

fn is_within_workspace(resolved: &Path, roots: &[PathBuf]) -> Result<(), CommandError> {
    if roots.is_empty() {
        return Err(CommandError::SecurityViolation(
            "No workspace folders are currently open".to_owned(),
        ));
    }
    let allowed = roots.iter().any(|root| {
        let canon_root = explorer::canonical(root).unwrap_or_else(|_| root.clone());
        resolved.starts_with(&canon_root)
    });
    if !allowed {
        return Err(CommandError::SecurityViolation(format!(
            "Path '{}' is outside currently open workspace folders",
            resolved.display()
        )));
    }
    Ok(())
}

pub(crate) fn validate_workspace_path(
    path: &Path,
    roots: &[PathBuf],
    allow_missing_leaf: bool,
) -> Result<PathBuf, CommandError> {
    if !path.is_absolute() {
        return Err(CommandError::SecurityViolation(format!(
            "Path must be absolute: {}",
            path.display()
        )));
    }
    let resolved = if let Ok(canon) = explorer::canonical(path) {
        canon
    } else if allow_missing_leaf {
        let Some(parent) = path.parent() else {
            return Err(CommandError::SecurityViolation(
                "Missing parent path".to_owned(),
            ));
        };
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return Err(CommandError::InvalidParams("Invalid file name".to_owned()));
        };
        file_ops::validate_entry_name(name)
            .map_err(|err| CommandError::InvalidParams(err.to_string()))?;
        let canon_parent = explorer::canonical(parent).map_err(|err| {
            CommandError::SecurityViolation(format!("Parent directory does not exist: {err}"))
        })?;
        canon_parent.join(name)
    } else {
        return Err(CommandError::Unavailable(format!(
            "Path does not exist: {}",
            path.display()
        )));
    };

    is_within_workspace(&resolved, roots)?;
    Ok(resolved)
}

fn resolve_leaf_path(path: &Path) -> Result<PathBuf, CommandError> {
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        let canon_parent = explorer::canonical(parent).map_err(|err| {
            CommandError::Unavailable(format!("Parent directory does not exist: {err}"))
        })?;
        let candidate = canon_parent.join(name);
        let meta = std::fs::symlink_metadata(&candidate).map_err(|_| {
            CommandError::Unavailable(format!("Path does not exist: {}", path.display()))
        })?;
        if meta.file_type().is_symlink() {
            return Ok(candidate);
        }
        explorer::canonical(&candidate).map_err(|_| {
            CommandError::Unavailable(format!("Path does not exist: {}", path.display()))
        })
    } else {
        explorer::canonical(path).map_err(|_| {
            CommandError::Unavailable(format!("Path does not exist: {}", path.display()))
        })
    }
}

pub(crate) fn validate_workspace_leaf_path(
    path: &Path,
    roots: &[PathBuf],
) -> Result<PathBuf, CommandError> {
    if !path.is_absolute() {
        return Err(CommandError::SecurityViolation(format!(
            "Path must be absolute: {}",
            path.display()
        )));
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        let canon_parent = explorer::canonical(parent).map_err(|err| {
            CommandError::Unavailable(format!("Parent directory does not exist: {err}"))
        })?;
        let candidate = canon_parent.join(name);
        is_within_workspace(&candidate, roots)?;
        let meta = std::fs::symlink_metadata(&candidate).map_err(|_| {
            CommandError::Unavailable(format!("Path does not exist: {}", path.display()))
        })?;
        if meta.file_type().is_symlink() {
            return Ok(candidate);
        }
        let resolved = explorer::canonical(&candidate).map_err(|_| {
            CommandError::Unavailable(format!("Path does not exist: {}", path.display()))
        })?;
        is_within_workspace(&resolved, roots)?;
        Ok(resolved)
    } else {
        let resolved = explorer::canonical(path).map_err(|_| {
            CommandError::Unavailable(format!("Path does not exist: {}", path.display()))
        })?;
        is_within_workspace(&resolved, roots)?;
        Ok(resolved)
    }
}

fn resolve_existing_ancestor_path(path: &Path) -> Result<PathBuf, CommandError> {
    let mut tail = Vec::new();
    let mut cur = path;
    if std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink())
        && let (Some(parent), Some(name)) = (path.parent(), path.file_name())
    {
        tail.push(name.to_os_string());
        cur = parent;
    }
    loop {
        if let Ok(canon) = explorer::canonical(cur) {
            let mut resolved = canon;
            for part in tail.into_iter().rev() {
                resolved.push(part);
            }
            return Ok(resolved);
        }
        let Some(name) = cur.file_name() else {
            return Err(CommandError::SecurityViolation(format!(
                "Could not resolve workspace ancestor for '{}'",
                path.display()
            )));
        };
        let Some(parent) = cur.parent() else {
            return Err(CommandError::SecurityViolation(format!(
                "Could not resolve workspace ancestor for '{}'",
                path.display()
            )));
        };
        tail.push(name.to_os_string());
        cur = parent;
    }
}

pub(crate) fn validate_undo_paths_in_workspace(
    paths: &[&Path],
    roots: &[PathBuf],
) -> Result<(), CommandError> {
    if roots.is_empty() {
        return Err(CommandError::SecurityViolation(
            "No workspace folders are currently open".to_owned(),
        ));
    }
    for &path in paths {
        if !path.is_absolute() {
            return Err(CommandError::SecurityViolation(format!(
                "Undo path must be absolute: {}",
                path.display()
            )));
        }
        let resolved = resolve_existing_ancestor_path(path)?;
        is_within_workspace(&resolved, roots)?;
    }
    Ok(())
}

#[must_use]
pub(crate) fn snapshot_live_saved(app: &AppView, cx: &App) -> Saved {
    let state = app.state().read(cx);
    let panel = app.explorer_entity().read(cx);
    let settings = panel.search_settings();
    let mut saved = Saved {
        model_profile: Some(settings.profile),
        compute_mode: settings.compute,
        indexing_resources: settings.resources,
        media_indexing: if settings.media_enabled {
            search::MediaIndexing::Enabled
        } else {
            search::MediaIndexing::Disabled
        },
        vision_detail: settings.vision_detail,
        smart_views: state.smart_views().to_vec(),
        concepts: state.concepts().to_vec(),
        folder_index_policies: panel.folder_index_policies().clone(),
        ..Saved::default()
    };
    saved.view.show_ignored = state.shows_ignored();
    saved
}

#[must_use]
pub(crate) fn metadata_to_json(meta: &FileMetadata) -> Value {
    let detail = match &meta.detail {
        MediaDetail::Image(img) => json!({
            "type": "image",
            "width": img.width,
            "height": img.height,
            "format": img.format,
            "color": img.color,
            "has_icc_profile": img.has_icc_profile,
            "description": img.description,
            "software": img.software,
            "generation_prompt": img.generation.as_ref().map(|g| g.prompt.clone()),
            "generation_source": img.generation.as_ref().map(|g| g.source),
        }),
        MediaDetail::Audio(audio) => json!({
            "type": "audio",
            "codec": audio.codec,
            "sample_rate": audio.sample_rate,
            "channels": audio.channels,
            "duration_ms": audio.duration_ms,
            "bpm": audio.bpm,
            "musical_key": audio.musical_key,
            "title": audio.title,
            "artist": audio.artist,
            "album": audio.album,
        }),
        MediaDetail::Video(video) => json!({
            "type": "video",
            "codec": video.codec,
            "width": video.width,
            "height": video.height,
            "fps": video.fps,
            "duration_ms": video.duration_ms,
            "has_audio": video.has_audio,
        }),
        MediaDetail::Text(text) => json!({
            "type": "text",
            "language": text.language,
            "lines": text.lines,
            "chars": text.chars,
            "truncated": text.truncated,
        }),
        MediaDetail::Other => json!({ "type": "other" }),
    };
    json!({
        "name": meta.name,
        "path": meta.path,
        "kind": meta.kind_label,
        "extension": meta.extension,
        "size_bytes": meta.size,
        "modified": meta.modified,
        "detail": detail,
    })
}

#[must_use]
#[expect(
    clippy::too_many_lines,
    reason = "assembles structured state sections for MCP and command snapshots"
)]
pub(crate) fn state_snapshot(app: &AppView, cx: &App, sections: Option<&[String]>) -> Value {
    let want =
        |name: &str| sections.is_none_or(|list| list.is_empty() || list.iter().any(|s| s == name));
    let state = app.state().read(cx);
    let panel = app.explorer_entity().read(cx);
    let mut map = serde_json::Map::new();

    if want("workspace") {
        map.insert(
            "workspace".to_owned(),
            json!({
                "open_folders": state.open_folder_roots(),
                "is_empty": state.is_empty(),
                "show_ignored": state.shows_ignored(),
                "following_folder": state.is_following_folder(),
                "scan_status": format!("{:?}", state.status()),
                "explorer_hidden": app.explorer_hidden(),
                "appearance": format!("{:?}", Appearance::current(cx)).to_ascii_lowercase(),
            }),
        );
    }
    if want("stage") || want("navigation") {
        let current_path = state.current_node().map(|(e, id)| e.tree().abs_path(id));
        let focused_path = state.pointed(false);
        map.insert(
            "stage".to_owned(),
            json!({
                "view": state.stage_view(),
                "folder_layout": state.folder_layout(),
                "current_path": current_path,
                "focused_row_path": focused_path,
                "stage_title": state.stage_title().map(|s| s.to_string()),
                "presenting": state.is_presenting(),
                "inspector_open": state.shows_inspector(),
                "related_open": state.shows_related(),
                "compare_open": state.shows_compare(),
                "compare_items": state.compare_items(),
                "can_go_back": state.can_go_back(),
                "can_go_forward": state.can_go_forward(),
                "tile_size": state.tile_size(),
                "tile_crop": state.tile_crop(),
            }),
        );
    }
    if want("filter") {
        let sort = state.sort();
        map.insert(
            "filter".to_owned(),
            json!({
                "query": state.query(),
                "kind": format!("{:?}", state.kind()).to_ascii_lowercase(),
                "sort_key": format!("{:?}", sort.key).to_ascii_lowercase(),
                "sort_direction": format!("{:?}", sort.direction).to_ascii_lowercase(),
            }),
        );
    }
    if want("selection") {
        let selected = state.selected_paths();
        let total = selected.len();
        let preview: Vec<PathBuf> = selected.into_iter().take(100).collect();
        map.insert(
            "selection".to_owned(),
            json!({
                "count": total,
                "truncated": total > preview.len(),
                "paths": preview,
            }),
        );
    }
    if want("search") {
        map.insert(
            "search".to_owned(),
            json!({
                "smart_views": state.smart_views().iter().map(|sv| json!({
                    "id": sv.id,
                    "name": sv.name,
                    "query": sv.query,
                    "mode": sv.mode,
                    "sensitivity": sv.sensitivity,
                })).collect::<Vec<_>>(),
                "concepts": state.concepts().iter().map(|c| json!({
                    "id": c.id,
                    "name": c.name,
                    "positives": c.positives.len(),
                    "negatives": c.negatives.len(),
                })).collect::<Vec<_>>(),
            }),
        );
    }
    if want("indexes") {
        let settings = panel.search_settings();
        map.insert(
            "indexes".to_owned(),
            json!({
                "store_configured": panel.search_store().is_some(),
                "model_installed": panel.has_installed_model(),
                "profile": settings.profile.id(),
                "compute_mode": format!("{:?}", settings.compute).to_ascii_lowercase(),
                "indexing_resources": settings.resources.id(),
                "media_enabled": settings.media_enabled,
                "indexing_paused": panel.indexing_paused(),
                "folder_policies": panel.folder_index_policies(),
            }),
        );
    }
    if want("shortcuts") && cx.has_global::<KeymapState>() {
        let km = cx.global::<KeymapState>();
        map.insert(
            "shortcuts".to_owned(),
            json!({
                "version": km.version(),
                "override_count": km.overrides().len(),
            }),
        );
    }
    if want("capabilities") {
        map.insert(
            "capabilities".to_owned(),
            json!({
                "mode": "live_gui",
                "gui_attached": true,
                "total_commands": CommandRegistry::global().all().len(),
            }),
        );
    }
    Value::Object(map)
}

fn index_root(
    app: &AppView,
    path: PathBuf,
    open_roots: &[PathBuf],
    enforce_workspace_bounds: bool,
    cx: &App,
) -> Result<PathBuf, CommandError> {
    let root = if enforce_workspace_bounds {
        validate_workspace_path(&path, open_roots, false)?
    } else {
        explorer::canonical(&path).unwrap_or(path)
    };
    if app.explorer_entity().read(cx).is_index_root(&root) {
        return Ok(root);
    }
    Err(CommandError::InvalidParams(format!(
        "'{}' is not a folder with its own index",
        root.display()
    )))
}

pub(crate) fn issues_under(
    store: &Path,
    profile: search::ModelProfile,
    targets: &[PathBuf],
    limit: usize,
) -> Result<Vec<Value>, String> {
    let issues = search::read_all_issues(store, profile)
        .map_err(|err| format!("Could not read the index: {err}"))?;
    Ok(issues
        .into_iter()
        .filter(|issue| {
            targets
                .iter()
                .any(|target| issue.abs_path.starts_with(target))
        })
        .take(limit)
        .map(|issue| {
            json!({
                "root": issue.root,
                "path": issue.rel_path,
                "severity": issue.severity.label().to_ascii_lowercase(),
                "category": issue.category.label(),
                "summary": issue.summary,
                "detail": issue.detail,
            })
        })
        .collect())
}

#[must_use]
pub(crate) fn is_background_command(id: &str) -> bool {
    matches!(
        id,
        "storage.analyze_folder"
            | "storage.compare_folders"
            | "search.query"
            | "search.find_similar"
            | "search.get_related"
            | "inspector.get_metadata"
            | "index.list_issues"
    )
}

pub(crate) struct PreparedBackgroundCommand {
    command_id: String,
    dry_run: bool,
    job: BackgroundCommandJob,
}

struct FindSimilarJob {
    query: search::Query,
    open_roots: Vec<PathBuf>,
    tree: Option<Arc<Tree>>,
    store_dir: Option<PathBuf>,
    settings: search::SearchSettings,
    limit: usize,
    open_in_stage: bool,
}

enum BackgroundCommandJob {
    StorageAnalyze {
        target: PathBuf,
    },
    StorageCompare {
        folder_a: PathBuf,
        folder_b: PathBuf,
        store_dir: PathBuf,
        profile: search::ModelProfile,
        open_roots: Vec<PathBuf>,
    },
    SearchQuery {
        cli_args: CliSearchArgs,
        store_dir: Option<PathBuf>,
        saved: Box<Saved>,
        stage_scope: Option<PathBuf>,
        open_in_stage: bool,
    },
    SearchFindSimilar(Box<FindSimilarJob>),
    SearchGetRelated {
        target: PathBuf,
        open_roots: Vec<PathBuf>,
        store_dir: PathBuf,
        profile: search::ModelProfile,
        limit: usize,
    },
    InspectMetadata {
        target: PathBuf,
    },
    IndexListIssues {
        store_dir: PathBuf,
        profile: search::ModelProfile,
        targets: Vec<PathBuf>,
    },
}

pub(crate) enum PostUiAction {
    None,
    OpenSearch(Box<SavedSmartView>),
    FindSimilar {
        text: String,
        seeds: Vec<SeedTerm>,
        kind: KindFilter,
    },
}

pub(crate) struct PreparedBackgroundOutcome {
    command_id: String,
    dry_run: bool,
    result: Value,
    post_ui_action: PostUiAction,
}

impl PreparedBackgroundOutcome {
    #[must_use]
    pub(crate) const fn requires_ui_navigation(&self) -> bool {
        !matches!(self.post_ui_action, PostUiAction::None)
    }
}

fn validate_caller(
    id: &str,
    caller: CommandCaller,
) -> Result<(&'static CommandSpec, bool), CommandError> {
    let reg = CommandRegistry::global();
    let spec = reg
        .get(id)
        .ok_or_else(|| CommandError::NotFound(format!("Unknown command: {id}")))?;

    let dry_run = match caller {
        CommandCaller::Ui => false,
        CommandCaller::Mcp { max_tier, dry_run } => {
            if !spec.mcp_exposed || spec.safety_tier == SafetyTier::InteractiveOnly {
                return Err(CommandError::PermissionDenied(format!(
                    "Command '{id}' is interactive-only and cannot be invoked via MCP"
                )));
            }
            if spec.safety_tier > max_tier {
                return Err(CommandError::PermissionDenied(format!(
                    "Command '{id}' requires safety tier '{}' (current MCP policy allows up to '{}')",
                    spec.safety_tier.as_str(),
                    max_tier.as_str()
                )));
            }
            dry_run
        }
    };
    Ok((spec, dry_run))
}

#[expect(
    clippy::too_many_lines,
    reason = "validates parameters and snapshots workspace/index context for every off-thread command"
)]
pub(crate) fn try_prepare_background_command(
    app: &AppView,
    id: &str,
    params: Value,
    caller: CommandCaller,
    cx: &mut Context<AppView>,
) -> Result<Option<PreparedBackgroundCommand>, CommandError> {
    let (spec, dry_run) = validate_caller(id, caller)?;
    if !is_background_command(id) {
        return Ok(None);
    }
    if matches!(caller, CommandCaller::Ui) {
        FrecencyState::record_global(spec.id, cx);
    }
    let enforce_workspace_bounds = matches!(caller, CommandCaller::Mcp { .. });
    let open_roots = app.state().read(cx).open_folder_roots();

    let job = match id {
        "storage.analyze_folder" => {
            let arg: OptionalPathParam = parse_params(params)?;
            let target = match arg.path {
                Some(p) => {
                    if enforce_workspace_bounds {
                        validate_workspace_path(&p, &open_roots, false)?
                    } else {
                        explorer::canonical(&p).unwrap_or(p)
                    }
                }
                None => open_roots.first().cloned().ok_or_else(|| {
                    CommandError::Unavailable("No open folder to analyze".to_owned())
                })?,
            };
            BackgroundCommandJob::StorageAnalyze { target }
        }
        "storage.compare_folders" => {
            let arg: CompareFoldersParam = parse_params(params)?;
            let folder_a = if enforce_workspace_bounds {
                validate_workspace_path(&arg.folder_a, &open_roots, false)?
            } else {
                explorer::canonical(&arg.folder_a).unwrap_or(arg.folder_a)
            };
            let folder_b = if enforce_workspace_bounds {
                validate_workspace_path(&arg.folder_b, &open_roots, false)?
            } else {
                explorer::canonical(&arg.folder_b).unwrap_or(arg.folder_b)
            };
            let panel = app.explorer_entity().read(cx);
            let Some(store_dir) = panel.search_store() else {
                return Err(CommandError::Unavailable(
                    "Search index store is not configured".to_owned(),
                ));
            };
            let profile = panel.search_settings().profile;
            BackgroundCommandJob::StorageCompare {
                folder_a,
                folder_b,
                store_dir,
                profile,
                open_roots,
            }
        }
        "search.query" => {
            let arg: SearchQueryParam = parse_params(params)?;
            if arg.open_in_stage
                && matches!(
                    caller,
                    CommandCaller::Mcp { max_tier, .. } if max_tier < SafetyTier::UiNavigation
                )
            {
                return Err(CommandError::PermissionDenied(
                    "Setting open_in_stage requires safety tier 'ui_navigation' (current MCP policy allows up to 'read_only')"
                        .to_owned(),
                ));
            }
            let explicit_single_folder = arg.folders.len() == 1;
            let folders = if arg.folders.is_empty() {
                open_roots
            } else if enforce_workspace_bounds {
                arg.folders
                    .iter()
                    .map(|p| validate_workspace_path(p, &open_roots, false))
                    .collect::<Result<Vec<_>, _>>()?
            } else {
                arg.folders
            };
            if folders.is_empty() {
                return Err(if enforce_workspace_bounds {
                    CommandError::SecurityViolation(
                        "No workspace folders are currently open".to_owned(),
                    )
                } else {
                    CommandError::Unavailable("No open folder to search".to_owned())
                });
            }
            let stage_scope = explicit_single_folder.then(|| folders[0].clone());
            let cli_args = CliSearchArgs {
                folders,
                kind: arg.kind.map_or(KindFilter::All, map_kind),
                mode: arg.mode.map_or(SearchMode::Hybrid, map_search_mode),
                sensitivity: arg
                    .sensitivity
                    .map_or(Sensitivity::Balanced, map_sensitivity),
                limit: arg.limit.unwrap_or(20).clamp(1, 200),
                query: arg.query,
            };
            let store_dir = app.explorer_entity().read(cx).search_store();
            let saved = Box::new(snapshot_live_saved(app, cx));
            BackgroundCommandJob::SearchQuery {
                cli_args,
                store_dir,
                saved,
                stage_scope,
                open_in_stage: arg.open_in_stage && !dry_run,
            }
        }
        "search.find_similar" => {
            let arg: FindSimilarParam = parse_params(params)?;
            if arg.open_in_stage
                && matches!(
                    caller,
                    CommandCaller::Mcp { max_tier, .. } if max_tier < SafetyTier::UiNavigation
                )
            {
                return Err(CommandError::PermissionDenied(
                    "Setting open_in_stage requires safety tier 'ui_navigation' (current MCP policy allows up to 'read_only')"
                        .to_owned(),
                ));
            }
            if arg.positive_paths.is_empty() {
                return Err(CommandError::InvalidParams(
                    "positive_paths must contain at least one file path".to_owned(),
                ));
            }
            let mut seeds = Vec::new();
            for p in &arg.positive_paths {
                let canon = if enforce_workspace_bounds {
                    validate_workspace_path(p, &open_roots, false)?
                } else {
                    explorer::canonical(p).unwrap_or_else(|_| p.clone())
                };
                seeds.push(SeedTerm::positive_file(canon));
            }
            for p in &arg.negative_paths {
                let canon = if enforce_workspace_bounds {
                    validate_workspace_path(p, &open_roots, false)?
                } else {
                    explorer::canonical(p).unwrap_or_else(|_| p.clone())
                };
                seeds.push(SeedTerm {
                    target: search::SeedTarget::File(canon),
                    polarity: SeedPolarity::Negative,
                });
            }
            let kind = arg.kind.map_or(KindFilter::All, map_kind);
            let text = arg.text.unwrap_or_default();
            let limit = arg.limit.unwrap_or(20).clamp(1, 100);
            let tree = app
                .state()
                .read(cx)
                .explorer()
                .map(|e| Arc::clone(e.tree()));
            let panel = app.explorer_entity().read(cx);
            let store_dir = panel.search_store();
            let settings = panel.search_settings();
            let open_in_stage =
                !dry_run && (arg.open_in_stage || matches!(caller, CommandCaller::Ui));
            let query = search::Query {
                text,
                kind,
                seeds,
                options: search::SearchOptions::default(),
            };
            BackgroundCommandJob::SearchFindSimilar(Box::new(FindSimilarJob {
                query,
                open_roots,
                tree,
                store_dir,
                settings,
                limit,
                open_in_stage,
            }))
        }
        "search.get_related" => {
            let arg: RelatedParam = parse_params(params)?;
            let raw_target = match arg.path {
                Some(p) => p,
                None => app
                    .state()
                    .read(cx)
                    .current_node()
                    .map(|(e, id)| e.tree().abs_path(id))
                    .ok_or_else(|| {
                        CommandError::Unavailable("No file is currently staged".to_owned())
                    })?,
            };
            let target = if enforce_workspace_bounds {
                validate_workspace_path(&raw_target, &open_roots, false)?
            } else {
                explorer::canonical(&raw_target).unwrap_or(raw_target)
            };
            let panel = app.explorer_entity().read(cx);
            let Some(store_dir) = panel.search_store() else {
                return Err(CommandError::Unavailable(
                    "Search index store is not configured".to_owned(),
                ));
            };
            let profile = panel.search_settings().profile;
            let limit = arg.limit.unwrap_or(12).clamp(1, 50);
            BackgroundCommandJob::SearchGetRelated {
                target,
                open_roots,
                store_dir,
                profile,
                limit,
            }
        }
        "inspector.get_metadata" => {
            let arg: OptionalPathParam = parse_params(params)?;
            let raw_target = match arg.path {
                Some(p) => p,
                None => app
                    .state()
                    .read(cx)
                    .current_node()
                    .map(|(e, id)| e.tree().abs_path(id))
                    .ok_or_else(|| {
                        CommandError::Unavailable("No file is currently staged".to_owned())
                    })?,
            };
            let target = if enforce_workspace_bounds {
                validate_workspace_path(&raw_target, &open_roots, false)?
            } else {
                explorer::canonical(&raw_target).unwrap_or(raw_target)
            };
            BackgroundCommandJob::InspectMetadata { target }
        }
        "index.list_issues" => {
            let arg: OptionalPathParam = parse_params(params)?;
            let panel = app.explorer_entity().read(cx);
            let Some(store_dir) = panel.search_store() else {
                return Err(CommandError::Unavailable(
                    "Search index store is not configured".to_owned(),
                ));
            };
            let profile = panel.search_settings().profile;
            let targets: Vec<PathBuf> = match arg.path {
                Some(p) => vec![if enforce_workspace_bounds {
                    validate_workspace_path(&p, &open_roots, false)?
                } else {
                    explorer::canonical(&p).unwrap_or(p)
                }],
                None => open_roots,
            };
            BackgroundCommandJob::IndexListIssues {
                store_dir,
                profile,
                targets,
            }
        }
        _ => return Ok(None),
    };

    Ok(Some(PreparedBackgroundCommand {
        command_id: id.to_owned(),
        dry_run,
        job,
    }))
}

#[expect(
    clippy::too_many_lines,
    reason = "executes prepared I/O and index commands off the GPUI UI thread with cancellation checks"
)]
pub(crate) fn run_prepared_background_command(
    prepared: PreparedBackgroundCommand,
    cancel: &AtomicBool,
) -> Result<PreparedBackgroundOutcome, CommandError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(CommandError::ExecutionFailed(
            "Request cancelled".to_owned(),
        ));
    }
    let (result, post_ui_action) = match prepared.job {
        BackgroundCommandJob::StorageAnalyze { target } => {
            let report = scan_storage(&target, cancel, None)
                .map_err(|err| CommandError::ExecutionFailed(err.to_string()))?;
            let root = report.node(explorer::StorageId::ROOT);
            let exts = report.extensions_filtered(SizeMetric::Allocated, &StorageFilter::default());
            let top_extensions: Vec<Value> = exts
                .into_iter()
                .take(15)
                .map(|(e, sz)| {
                    json!({
                        "extension": e.ext,
                        "files": e.files,
                        "logical_bytes": sz.logical,
                        "allocated_bytes": sz.allocated,
                    })
                })
                .collect();
            let top_files: Vec<Value> = report
                .top_files(SizeMetric::Allocated)
                .iter()
                .take(15)
                .map(|f| {
                    json!({
                        "path": report.top_file_path(f),
                        "logical_bytes": f.size.logical,
                        "allocated_bytes": f.size.allocated,
                    })
                })
                .collect();
            (
                json!({
                    "folder": target,
                    "logical_bytes": root.size.logical,
                    "allocated_bytes": root.size.allocated,
                    "file_count": root.files,
                    "dir_count": root.folders,
                    "unreadable_entries": report.unreadable_count(),
                    "top_extensions": top_extensions,
                    "top_files": top_files,
                }),
                PostUiAction::None,
            )
        }
        BackgroundCommandJob::StorageCompare {
            folder_a,
            folder_b,
            store_dir,
            profile,
            open_roots,
        } => {
            let items_a = search::slab_cache::centroids_for_scope(
                &store_dir,
                profile,
                &open_roots,
                &folder_a,
            )
            .map_err(|err| CommandError::ExecutionFailed(err.to_string()))?;
            if cancel.load(Ordering::Relaxed) {
                return Err(CommandError::ExecutionFailed(
                    "Comparison cancelled".to_owned(),
                ));
            }
            let items_b = search::slab_cache::centroids_for_scope(
                &store_dir,
                profile,
                &open_roots,
                &folder_b,
            )
            .map_err(|err| CommandError::ExecutionFailed(err.to_string()))?;
            if items_a.is_empty() || items_b.is_empty() {
                return Err(CommandError::Unavailable(
                    "Both folders must have indexed embeddings to compare semantically".to_owned(),
                ));
            }
            let diff = search::diff::compare_folder_centroids(
                folder_a, &items_a, folder_b, &items_b, 10, cancel,
            )
            .ok_or_else(|| CommandError::ExecutionFailed("Comparison cancelled".to_owned()))?;
            (
                json!({
                    "folder_a": diff.folder_a,
                    "folder_b": diff.folder_b,
                    "overlap_pct": diff.overlap_pct,
                    "gaps_in_b_total": diff.gaps_in_b.total,
                    "gaps_in_a_total": diff.gaps_in_a.total,
                    "least_like_in_b": diff.gaps_in_b.least_like.iter().map(|i| json!({"path": i.path, "score": i.score})).collect::<Vec<_>>(),
                    "least_like_in_a": diff.gaps_in_a.least_like.iter().map(|i| json!({"path": i.path, "score": i.score})).collect::<Vec<_>>(),
                }),
                PostUiAction::None,
            )
        }
        BackgroundCommandJob::SearchQuery {
            cli_args,
            store_dir,
            saved,
            stage_scope,
            open_in_stage,
        } => {
            let (output, _) = execute_cli_search(
                &cli_args,
                store_dir.as_deref(),
                Some(&saved),
                search::backend::encode_query_read_only,
            );
            if cancel.load(Ordering::Relaxed) {
                return Err(CommandError::ExecutionFailed(
                    "Request cancelled".to_owned(),
                ));
            }
            let val = serde_json::to_value(output)
                .map_err(|err| CommandError::ExecutionFailed(err.to_string()))?;
            let action = if open_in_stage {
                PostUiAction::OpenSearch(Box::new(SavedSmartView {
                    id: String::new(),
                    name: String::new(),
                    query: cli_args.query,
                    seeds: Vec::new(),
                    kind: cli_args.kind,
                    scope: stage_scope,
                    mode: cli_args.mode,
                    sensitivity: cli_args.sensitivity,
                }))
            } else {
                PostUiAction::None
            };
            (val, action)
        }
        BackgroundCommandJob::SearchFindSimilar(job) => {
            let FindSimilarJob {
                query,
                open_roots,
                tree,
                store_dir,
                settings,
                limit,
                open_in_stage,
            } = *job;
            let hits = search::hybrid::find_similar_with_steering(
                store_dir.as_deref(),
                settings,
                &open_roots,
                tree.as_deref(),
                &query,
                limit,
                cancel,
            )
            .map_err(|err| CommandError::ExecutionFailed(err.to_string()))?;
            if cancel.load(Ordering::Relaxed) {
                return Err(CommandError::ExecutionFailed(
                    "Request cancelled".to_owned(),
                ));
            }
            let hits_json: Vec<Value> = hits
                .into_iter()
                .map(|hit| {
                    json!({
                        "path": hit.path,
                        "kind": format!("{:?}", hit.kind).to_ascii_lowercase(),
                        "similarity_pct": hit.provenance.score_pct,
                    })
                })
                .collect();
            let seed_count = query.seeds.len();
            let action = if open_in_stage {
                PostUiAction::FindSimilar {
                    text: query.text,
                    seeds: query.seeds,
                    kind: query.kind,
                }
            } else {
                PostUiAction::None
            };
            (
                json!({
                    "opened_in_stage": open_in_stage,
                    "seed_count": seed_count,
                    "results": hits_json,
                }),
                action,
            )
        }
        BackgroundCommandJob::SearchGetRelated {
            target,
            open_roots,
            store_dir,
            profile,
            limit,
        } => {
            let hits = search::slab_cache::related_hits(
                &store_dir,
                profile,
                &open_roots,
                &target,
                Sensitivity::Balanced.similar_min_score(),
                limit,
            )
            .unwrap_or_default();
            if cancel.load(Ordering::Relaxed) {
                return Err(CommandError::ExecutionFailed(
                    "Request cancelled".to_owned(),
                ));
            }
            (
                json!({
                    "target": target,
                    "neighbors": hits.into_iter().map(|h| json!({
                        "path": h.path,
                        "kind": format!("{:?}", h.kind).to_ascii_lowercase(),
                        "similarity_pct": h.provenance.score_pct,
                    })).collect::<Vec<_>>(),
                }),
                PostUiAction::None,
            )
        }
        BackgroundCommandJob::InspectMetadata { target } => {
            let meta = metadata::inspect_file(&target, cancel).ok_or_else(|| {
                if cancel.load(Ordering::Relaxed) {
                    CommandError::ExecutionFailed("Request cancelled".to_owned())
                } else {
                    CommandError::Unavailable(format!(
                        "Could not inspect metadata for '{}'",
                        target.display()
                    ))
                }
            })?;
            (metadata_to_json(&meta), PostUiAction::None)
        }
        BackgroundCommandJob::IndexListIssues {
            store_dir,
            profile,
            targets,
        } => {
            let all_issues = issues_under(&store_dir, profile, &targets, 100)
                .map_err(CommandError::ExecutionFailed)?;
            if cancel.load(Ordering::Relaxed) {
                return Err(CommandError::ExecutionFailed(
                    "Request cancelled".to_owned(),
                ));
            }
            (
                json!({ "count": all_issues.len(), "issues": all_issues }),
                PostUiAction::None,
            )
        }
    };

    Ok(PreparedBackgroundOutcome {
        command_id: prepared.command_id,
        dry_run: prepared.dry_run,
        result,
        post_ui_action,
    })
}

pub(crate) fn finalize_background_command(
    app: &mut AppView,
    outcome: PreparedBackgroundOutcome,
    cx: &mut Context<AppView>,
) -> CommandOutcome {
    match outcome.post_ui_action {
        PostUiAction::None => {}
        PostUiAction::OpenSearch(view) => {
            app.state()
                .update(cx, |s, cx| s.open_search_with_view(*view, cx));
        }
        PostUiAction::FindSimilar { text, seeds, kind } => {
            app.state()
                .update(cx, |s, cx| s.open_similar_query(text, seeds, kind, cx));
        }
    }
    let delta = state_snapshot(
        app,
        cx,
        Some(&[
            "stage".to_owned(),
            "filter".to_owned(),
            "selection".to_owned(),
        ]),
    );
    CommandOutcome {
        ok: true,
        command_id: outcome.command_id,
        dry_run: outcome.dry_run,
        result: outcome.result,
        state_delta: delta,
        warnings: Vec::new(),
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "central command dispatcher routes every registered command through one policy-enforced entry point"
)]
pub(crate) fn execute(
    app: &mut AppView,
    id: &str,
    params: Value,
    caller: CommandCaller,
    window: &mut Window,
    cx: &mut Context<AppView>,
) -> Result<CommandOutcome, CommandError> {
    if let Some(prepared) = try_prepare_background_command(app, id, params.clone(), caller, cx)? {
        let stop = AtomicBool::new(false);
        let out = run_prepared_background_command(prepared, &stop)?;
        return Ok(finalize_background_command(app, out, cx));
    }

    let (spec, dry_run) = validate_caller(id, caller)?;

    if matches!(caller, CommandCaller::Ui) {
        FrecencyState::record_global(spec.id, cx);
    }

    let enforce_workspace_bounds = matches!(caller, CommandCaller::Mcp { .. });
    let open_roots = app.state().read(cx).open_folder_roots();
    let mut warnings = Vec::new();

    let result = match id {
        "workspace.get_snapshot" => state_snapshot(app, cx, None),
        "workspace.list_folders" => json!({ "folders": open_roots }),
        "workspace.remove_folder_path" => {
            let arg: PathParam = parse_params(params)?;
            let target = if enforce_workspace_bounds {
                validate_workspace_path(&arg.path, &open_roots, false)?
            } else {
                explorer::canonical(&arg.path).unwrap_or(arg.path)
            };
            let is_root = {
                let s = app.state().read(cx);
                s.node_on_disk(&target).is_some_and(|n| s.is_folder_row(n))
            };
            if !is_root {
                return Err(CommandError::Unavailable(format!(
                    "Folder '{}' is not a top-level sidebar root",
                    target.display()
                )));
            }
            if dry_run {
                json!({ "would_remove": target })
            } else {
                app.state().update(cx, |s, cx| {
                    if let Some(node) = s.node_on_disk(&target)
                        && s.is_folder_row(node)
                    {
                        s.remove_folder(node, cx);
                    }
                });
                json!({ "removed": target })
            }
        }
        "nav.open_path" => {
            let arg: PathParam = parse_params(params)?;
            let target = if enforce_workspace_bounds {
                validate_workspace_path(&arg.path, &open_roots, false)?
            } else {
                explorer::canonical(&arg.path).unwrap_or(arg.path)
            };
            let exists = app.state().read(cx).node_on_disk(&target).is_some();
            if !exists {
                return Err(CommandError::Unavailable(format!(
                    "Path '{}' is not listed in the active workspace tree",
                    target.display()
                )));
            }
            if dry_run {
                json!({ "would_open": target })
            } else {
                app.state().update(cx, |s, cx| {
                    if let Some(node) = s.node_on_disk(&target) {
                        s.navigate(node, cx);
                    }
                });
                json!({ "opened": target })
            }
        }
        "nav.focus_pane" => {
            let arg: FocusPaneParam = parse_params(params)?;
            if dry_run {
                json!({ "would_focus": arg.pane })
            } else {
                app.focus_pane_by_arg(arg.pane, window, cx);
                json!({ "focused": arg.pane })
            }
        }
        "nav.expand_subtree" | "nav.collapse_subtree" => {
            let arg: PathParam = parse_params(params)?;
            let target = if enforce_workspace_bounds {
                validate_workspace_path(&arg.path, &open_roots, false)?
            } else {
                explorer::canonical(&arg.path).unwrap_or(arg.path)
            };
            let expand = id == "nav.expand_subtree";
            let exists = app.state().read(cx).node_on_disk(&target).is_some();
            if !exists {
                return Err(CommandError::Unavailable(format!(
                    "Directory '{}' is not in the workspace tree",
                    target.display()
                )));
            }
            if dry_run {
                json!({ "path": target, "would_expand": expand })
            } else {
                app.state().update(cx, |s, cx| {
                    if let Some(node) = s.node_on_disk(&target) {
                        if expand {
                            s.expand_subtree(node, cx);
                        } else {
                            s.collapse_subtree(node, cx);
                        }
                    }
                });
                json!({ "path": target, "expanded": expand })
            }
        }
        "view.set_folder_layout" => {
            let arg: FolderLayoutParam = parse_params(params)?;
            let layout = match arg.layout {
                FolderLayoutArg::Gallery => FolderLayout::Gallery,
                FolderLayoutArg::List => FolderLayout::List,
                FolderLayoutArg::Storage => FolderLayout::Storage,
                FolderLayoutArg::Atlas => FolderLayout::Atlas,
            };
            if dry_run {
                json!({ "would_set_folder_layout": layout })
            } else {
                app.state()
                    .update(cx, |s, cx| s.set_folder_layout(layout, cx));
                json!({ "folder_layout": layout })
            }
        }
        "view.set_appearance" => {
            let arg: AppearanceParam = parse_params(params)?;
            let appearance = match arg.appearance {
                AppearanceArg::System => Appearance::System,
                AppearanceArg::Light => Appearance::Light,
                AppearanceArg::Dark => Appearance::Dark,
            };
            if dry_run {
                json!({ "would_set_appearance": arg.appearance })
            } else {
                crate::theme::set_appearance(appearance, window, cx);
                json!({ "appearance": arg.appearance })
            }
        }
        "view.set_tile_size" => {
            let arg: TileSizeParam = parse_params(params)?;
            if dry_run {
                json!({ "would_set_tile_size": arg.pixels })
            } else {
                app.state()
                    .update(cx, |s, cx| s.set_tile_size(arg.pixels, cx));
                let actual = app.state().read(cx).tile_size();
                json!({ "tile_size": actual })
            }
        }
        "view.set_tile_crop" => {
            let arg: TileCropParam = parse_params(params)?;
            let wanted = match arg.crop {
                TileCropArg::Fit => TileCrop::Fit,
                TileCropArg::Fill => TileCrop::Fill,
            };
            if dry_run {
                json!({ "would_set_tile_crop": wanted })
            } else {
                app.state().update(cx, |s, cx| {
                    if s.tile_crop() != wanted {
                        s.toggle_tile_crop(cx);
                    }
                });
                json!({ "tile_crop": wanted })
            }
        }
        "filter.set_query" => {
            let arg: FilterQueryParam = parse_params(params)?;
            if dry_run {
                json!({ "would_set_query": arg.query })
            } else {
                app.state()
                    .update(cx, |s, cx| s.set_query_external(&arg.query, cx));
                json!({ "query": arg.query })
            }
        }
        "filter.set_kind" => {
            let arg: FilterKindParam = parse_params(params)?;
            if dry_run {
                json!({ "would_set_kind": arg.kind })
            } else {
                app.state()
                    .update(cx, |s, cx| s.set_kind(map_kind(arg.kind), cx));
                json!({ "kind": arg.kind })
            }
        }
        "sort.set" => {
            let arg: SortParam = parse_params(params)?;
            let key = match arg.key {
                SortKeyArg::Name => SortKey::Name,
                SortKeyArg::Type => SortKey::Type,
                SortKeyArg::Size => SortKey::Size,
            };
            let current = app.state().read(cx).sort();
            let direction = match arg.direction {
                Some(SortDirectionArg::Ascending) => Direction::Ascending,
                Some(SortDirectionArg::Descending) => Direction::Descending,
                None => current.direction,
            };
            let next = Sort { key, direction };
            if dry_run {
                json!({
                    "would_set_key": arg.key,
                    "would_set_direction": format!("{:?}", next.direction).to_ascii_lowercase(),
                })
            } else {
                app.state().update(cx, |s, cx| s.set_sort(next, cx));
                json!({
                    "key": arg.key,
                    "direction": format!("{:?}", next.direction).to_ascii_lowercase(),
                })
            }
        }
        "selection.get_checked" => {
            let paths = app.state().read(cx).selected_paths();
            json!({ "count": paths.len(), "paths": paths })
        }
        "selection.set_checked" => {
            let arg: SelectionPathsParam = parse_params(params)?;
            let mut resolved = Vec::with_capacity(arg.paths.len());
            for p in &arg.paths {
                let valid = if enforce_workspace_bounds {
                    validate_workspace_path(p, &open_roots, false)?
                } else {
                    explorer::canonical(p).unwrap_or_else(|_| p.clone())
                };
                resolved.push(valid);
            }
            if dry_run {
                let state = app.state().read(cx);
                let matching = resolved
                    .iter()
                    .filter(|path| state.node_on_disk(path).is_some())
                    .count();
                json!({
                    "would_update": matching,
                    "checked": arg.checked,
                    "replace": arg.replace,
                })
            } else {
                let updated = app.state().update(cx, |s, cx| {
                    if arg.replace {
                        s.clear_selection(cx);
                    }
                    let mut changed = 0_usize;
                    for path in &resolved {
                        let Some(node) = s.node_on_disk(path) else {
                            continue;
                        };
                        let check = s
                            .explorer()
                            .and_then(|e| Some(e.check(e.tree().node(node)?)))
                            .unwrap_or(Check::Off);
                        let toggles = match (check, arg.checked) {
                            (Check::On, true) | (Check::Off, false) => 0,
                            (Check::Mixed, false) => 2,
                            _ => 1,
                        };
                        for _ in 0..toggles {
                            s.toggle_check(node, cx);
                        }
                        changed += usize::from(toggles > 0);
                    }
                    changed
                });
                json!({
                    "changed": updated,
                    "selected_count": app.state().read(cx).selected_count(),
                })
            }
        }
        "compare.open_files" => {
            let arg: PathsParam = parse_params(params)?;
            if !(2..=4).contains(&arg.paths.len()) {
                return Err(CommandError::InvalidParams(
                    "Compare requires between 2 and 4 file paths".to_owned(),
                ));
            }
            let mut resolved = Vec::with_capacity(arg.paths.len());
            for p in &arg.paths {
                resolved.push(if enforce_workspace_bounds {
                    validate_workspace_path(p, &open_roots, false)?
                } else {
                    explorer::canonical(p).unwrap_or_else(|_| p.clone())
                });
            }
            if dry_run {
                json!({ "would_compare": resolved })
            } else {
                let opened = app
                    .state()
                    .update(cx, |s, cx| s.open_compare(resolved.clone(), cx));
                if !opened {
                    return Err(CommandError::Unavailable(
                        "Could not open Compare view for the supplied paths".to_owned(),
                    ));
                }
                json!({ "comparing": resolved })
            }
        }
        "file.move_to_trash" => {
            if params.is_object() && params.get("paths").is_some() {
                let arg: PathsParam = parse_params(params)?;
                let mut validated = Vec::with_capacity(arg.paths.len());
                for p in &arg.paths {
                    let target = if enforce_workspace_bounds {
                        validate_workspace_leaf_path(p, &open_roots)?
                    } else {
                        resolve_leaf_path(p)?
                    };
                    if app.state().read(cx).is_top_level_path(&target) {
                        return Err(CommandError::SecurityViolation(format!(
                            "Refusing to trash top-level workspace root: {}",
                            target.display()
                        )));
                    }
                    validated.push(target);
                }
                if validated.is_empty() {
                    return Err(CommandError::InvalidParams(
                        "paths cannot be empty".to_owned(),
                    ));
                }
                if dry_run {
                    json!({
                        "would_trash": validated,
                        "reversible": true,
                    })
                } else {
                    app.enqueue_programmatic_trash(
                        validated.clone(),
                        enforce_workspace_bounds,
                        window,
                        cx,
                    );
                    json!({ "queued_trash": validated })
                }
            } else if !enforce_workspace_bounds && let Some(action) = spec.build_gpui_action() {
                if dry_run {
                    json!({ "would_dispatch": spec.id })
                } else {
                    window.dispatch_action(action, cx);
                    json!({ "dispatched": spec.id })
                }
            } else {
                return Err(CommandError::InvalidParams(
                    "Missing paths parameter".to_owned(),
                ));
            }
        }
        "file.move_paths" | "file.copy_paths" => {
            let is_move = id == "file.move_paths";
            let arg: TransferParam = parse_params(params)?;
            let dest = if enforce_workspace_bounds {
                validate_workspace_path(&arg.destination, &open_roots, false)?
            } else {
                explorer::canonical(&arg.destination).unwrap_or(arg.destination)
            };
            if !dest.is_dir() {
                return Err(CommandError::InvalidParams(format!(
                    "Destination is not a directory: {}",
                    dest.display()
                )));
            }
            let mut sources = Vec::with_capacity(arg.sources.len());
            for p in &arg.sources {
                let target = if enforce_workspace_bounds {
                    validate_workspace_leaf_path(p, &open_roots)?
                } else {
                    resolve_leaf_path(p)?
                };
                if is_move && app.state().read(cx).is_top_level_path(&target) {
                    return Err(CommandError::SecurityViolation(format!(
                        "Refusing to move top-level workspace root: {}",
                        target.display()
                    )));
                }
                if file_ops::is_same_or_descendant(&target, &dest) {
                    return Err(CommandError::InvalidParams(format!(
                        "Cannot transfer '{}' into itself or a descendant",
                        target.display()
                    )));
                }
                sources.push(target);
            }
            let conflicts = file_ops::detect_conflicts(&sources, &dest, is_move);
            let policy = arg
                .overwrite_policy
                .map_or(ConflictPolicy::Fail, map_conflict_policy);
            if dry_run {
                json!({
                    "operation": if is_move { "move" } else { "copy" },
                    "sources": sources,
                    "destination": dest,
                    "policy": format!("{policy:?}").to_ascii_lowercase(),
                    "conflict_count": conflicts.len(),
                    "conflicts": conflicts,
                })
            } else {
                if !conflicts.is_empty() && policy == ConflictPolicy::Fail {
                    return Err(CommandError::ExecutionFailed(format!(
                        "{} destination name conflict(s); pass overwrite_policy (skip, keep_both, replace) or resolve conflicts",
                        conflicts.len()
                    )));
                }
                app.enqueue_programmatic_transfer(
                    sources.clone(),
                    dest.clone(),
                    is_move,
                    policy,
                    enforce_workspace_bounds,
                    window,
                    cx,
                );
                json!({
                    "queued": true,
                    "operation": if is_move { "move" } else { "copy" },
                    "sources": sources,
                    "destination": dest,
                })
            }
        }
        "file.rename_path" => {
            let arg: RenameParam = parse_params(params)?;
            let target = if enforce_workspace_bounds {
                validate_workspace_leaf_path(&arg.path, &open_roots)?
            } else {
                resolve_leaf_path(&arg.path)?
            };
            if app.state().read(cx).is_top_level_path(&target) {
                return Err(CommandError::SecurityViolation(
                    "Refusing to rename a top-level workspace root".to_owned(),
                ));
            }
            let valid_name = file_ops::validate_entry_name(&arg.new_name)
                .map_err(|err| CommandError::InvalidParams(err.to_string()))?
                .to_owned();
            let dest = target
                .parent()
                .ok_or_else(|| CommandError::InvalidParams("Target has no parent".to_owned()))?
                .join(&valid_name);
            let collision = dest != target && file_ops::rename_collides(&target, &dest);
            if dry_run {
                json!({
                    "path": target,
                    "new_name": valid_name,
                    "destination": dest,
                    "would_collide": collision,
                })
            } else {
                if collision {
                    return Err(CommandError::ExecutionFailed(format!(
                        "Destination already exists: {}",
                        dest.display()
                    )));
                }
                app.enqueue_programmatic_rename(
                    target.clone(),
                    valid_name.clone(),
                    enforce_workspace_bounds,
                    window,
                    cx,
                );
                json!({ "queued_rename": target, "new_name": valid_name })
            }
        }
        "file.create_folder" => {
            let arg: NewFolderParam = parse_params(params)?;
            let parent = if enforce_workspace_bounds {
                validate_workspace_path(&arg.parent, &open_roots, false)?
            } else {
                explorer::canonical(&arg.parent).unwrap_or(arg.parent)
            };
            if !parent.is_dir() {
                return Err(CommandError::InvalidParams(format!(
                    "Parent is not a directory: {}",
                    parent.display()
                )));
            }
            let folder_name = match arg.name {
                Some(raw) => file_ops::validate_entry_name(&raw)
                    .map_err(|err| CommandError::InvalidParams(err.to_string()))?
                    .to_owned(),
                None => file_ops::unique_new_folder_name(&parent, "Untitled Folder"),
            };
            let created_path = parent.join(&folder_name);
            let exists = file_ops::path_exists_no_follow(&created_path);
            if dry_run {
                json!({
                    "parent": parent,
                    "name": folder_name,
                    "would_create": created_path,
                    "exists": exists,
                })
            } else {
                if exists {
                    return Err(CommandError::ExecutionFailed(format!(
                        "Destination already exists: {}",
                        created_path.display()
                    )));
                }
                app.enqueue_programmatic_new_folder(
                    parent,
                    folder_name,
                    enforce_workspace_bounds,
                    window,
                    cx,
                );
                json!({ "queued_create": created_path, "created": created_path })
            }
        }
        "file.undo" => {
            let undo_id = if params.is_object() && params.get("undo_id").is_some() {
                let arg: UndoParam = parse_params(params)?;
                arg.undo_id.map(UndoId::from_raw)
            } else {
                None
            };
            if enforce_workspace_bounds {
                let state = app.state().read(cx);
                if let Some(entry) = state.peek_undo_entry(undo_id) {
                    let paths = entry.workspace_paths();
                    validate_undo_paths_in_workspace(&paths, &open_roots)?;
                } else if dry_run || !app.has_pending_file_ops() {
                    return Err(CommandError::Unavailable(
                        "No file operation is available to undo".to_owned(),
                    ));
                }
            }
            if dry_run {
                json!({ "would_undo": undo_id.map(UndoId::raw) })
            } else {
                app.enqueue_programmatic_undo(undo_id, enforce_workspace_bounds, window, cx);
                json!({ "queued_undo": true })
            }
        }
        "search.list_smart_views" => {
            let views = app.state().read(cx).smart_views().to_vec();
            json!({
                "smart_views": views.into_iter().map(|sv| json!({
                    "id": sv.id,
                    "name": sv.name,
                    "query": sv.query,
                    "kind": format!("{:?}", sv.kind).to_ascii_lowercase(),
                    "mode": sv.mode,
                    "sensitivity": sv.sensitivity,
                    "scope": sv.scope,
                })).collect::<Vec<_>>(),
            })
        }
        "search.open_smart_view" => {
            let arg: IdOrNameParam = parse_params(params)?;
            let view = app
                .state()
                .read(cx)
                .smart_views()
                .iter()
                .find(|sv| sv.id == arg.id_or_name || sv.name.eq_ignore_ascii_case(&arg.id_or_name))
                .cloned()
                .ok_or_else(|| {
                    CommandError::NotFound(format!("Smart View not found: {}", arg.id_or_name))
                })?;
            if enforce_workspace_bounds {
                for seed in &view.seeds {
                    validate_workspace_path(&seed.path, &open_roots, false)?;
                }
                if let Some(ref scope) = view.scope {
                    validate_workspace_path(scope, &open_roots, false)?;
                }
            }
            let id_found = view.id;
            if dry_run {
                json!({ "would_open_smart_view": id_found })
            } else {
                app.state()
                    .update(cx, |s, cx| s.open_smart_view(&id_found, cx));
                json!({ "opened_smart_view": id_found })
            }
        }
        "search.save_smart_view" => {
            let arg: SaveSmartViewParam = parse_params(params)?;
            let mut seeds = Vec::new();
            for p in arg.positive_paths {
                let valid = if enforce_workspace_bounds {
                    validate_workspace_path(&p, &open_roots, false)?
                } else {
                    p
                };
                seeds.push(SavedSeed {
                    path: valid,
                    polarity: SeedPolarity::Positive,
                });
            }
            for p in arg.negative_paths {
                let valid = if enforce_workspace_bounds {
                    validate_workspace_path(&p, &open_roots, false)?
                } else {
                    p
                };
                seeds.push(SavedSeed {
                    path: valid,
                    polarity: SeedPolarity::Negative,
                });
            }
            let scope = match arg.scope {
                Some(p) if enforce_workspace_bounds => {
                    Some(validate_workspace_path(&p, &open_roots, false)?)
                }
                other => other,
            };
            let view = SavedSmartView {
                id: String::new(),
                name: arg.name.clone(),
                query: arg.query,
                seeds,
                kind: arg.kind.map_or(KindFilter::All, map_kind),
                scope,
                mode: arg.mode.map_or(SearchMode::Hybrid, map_search_mode),
                sensitivity: arg
                    .sensitivity
                    .map_or(Sensitivity::Balanced, map_sensitivity),
            };
            if !view.has_criteria() {
                return Err(CommandError::InvalidParams(
                    "Smart View requires non-empty query or at least one seed path".to_owned(),
                ));
            }
            if dry_run {
                json!({ "would_save": arg.name })
            } else {
                app.state().update(cx, |s, cx| s.pin_smart_view(view, cx));
                json!({ "saved": arg.name })
            }
        }
        "search.delete_smart_view" => {
            let arg: IdOrNameParam = parse_params(params)?;
            let id_found = app
                .state()
                .read(cx)
                .smart_views()
                .iter()
                .find(|sv| sv.id == arg.id_or_name || sv.name.eq_ignore_ascii_case(&arg.id_or_name))
                .map(|sv| sv.id.clone())
                .ok_or_else(|| {
                    CommandError::NotFound(format!("Smart View not found: {}", arg.id_or_name))
                })?;
            if dry_run {
                json!({ "would_delete_smart_view": id_found })
            } else {
                app.state()
                    .update(cx, |s, cx| s.unpin_smart_view(&id_found, cx));
                json!({ "deleted_smart_view": id_found })
            }
        }
        "search.list_concepts" => {
            let concepts = app.state().read(cx).concepts().to_vec();
            json!({
                "concepts": concepts.into_iter().map(|c| json!({
                    "id": c.id,
                    "name": c.name,
                    "positives": c.positives,
                    "negatives": c.negatives,
                    "trained": !c.weights.is_empty(),
                })).collect::<Vec<_>>(),
            })
        }
        "search.open_concept" => {
            let arg: IdOrNameParam = parse_params(params)?;
            let concept = app
                .state()
                .read(cx)
                .concepts()
                .iter()
                .find(|c| c.id == arg.id_or_name || c.name.eq_ignore_ascii_case(&arg.id_or_name))
                .cloned()
                .ok_or_else(|| {
                    CommandError::NotFound(format!("Concept not found: {}", arg.id_or_name))
                })?;
            if enforce_workspace_bounds {
                for path in concept.positives.iter().chain(&concept.negatives) {
                    validate_workspace_path(path, &open_roots, false)?;
                }
            }
            let id_found = concept.id;
            if dry_run {
                json!({ "would_open_concept": id_found })
            } else {
                app.state()
                    .update(cx, |s, cx| s.open_concept(&id_found, cx));
                json!({ "opened_concept": id_found })
            }
        }
        "search.delete_concept" => {
            let arg: IdOrNameParam = parse_params(params)?;
            let id_found = app
                .state()
                .read(cx)
                .concepts()
                .iter()
                .find(|c| c.id == arg.id_or_name || c.name.eq_ignore_ascii_case(&arg.id_or_name))
                .map(|c| c.id.clone())
                .ok_or_else(|| {
                    CommandError::NotFound(format!("Concept not found: {}", arg.id_or_name))
                })?;
            if dry_run {
                json!({ "would_delete_concept": id_found })
            } else {
                app.state()
                    .update(cx, |s, cx| s.delete_concept(&id_found, cx));
                json!({ "deleted_concept": id_found })
            }
        }
        "atlas.open_compass" => {
            if dry_run {
                json!({ "would_open_compass": true })
            } else {
                app.state()
                    .update(cx, |s, cx| s.set_folder_layout(FolderLayout::Atlas, cx));
                let atlas = app.stage_entity().read(cx).atlas().clone();
                atlas.update(cx, |atlas, cx| {
                    atlas.open_compass_controls(window, cx);
                });
                json!({ "compass_opened": true })
            }
        }
        "atlas.set_compass_axes" => {
            let arg: CompassAxesParam = parse_params(params)?;
            if dry_run {
                json!({
                    "would_set_compass": true,
                    "x_neg": arg.x_neg,
                    "x_pos": arg.x_pos,
                    "y_neg": arg.y_neg,
                    "y_pos": arg.y_pos,
                })
            } else {
                app.state()
                    .update(cx, |s, cx| s.set_folder_layout(FolderLayout::Atlas, cx));
                let atlas = app.stage_entity().read(cx).atlas().clone();
                atlas.update(cx, |atlas, cx| {
                    atlas.set_compass_axes(
                        &arg.x_neg,
                        &arg.x_pos,
                        arg.y_neg.as_deref(),
                        arg.y_pos.as_deref(),
                        window,
                        cx,
                    );
                });
                json!({
                    "x_neg": arg.x_neg,
                    "x_pos": arg.x_pos,
                    "y_neg": arg.y_neg,
                    "y_pos": arg.y_pos,
                })
            }
        }
        "atlas.clear_compass" => {
            if dry_run {
                json!({ "would_clear_compass": true })
            } else {
                let atlas = app.stage_entity().read(cx).atlas().clone();
                atlas.update(cx, crate::stage::AtlasView::clear_compass);
                json!({ "compass_cleared": true })
            }
        }
        "storage.switch_tab" => {
            let arg: StorageTabParam = parse_params(params)?;
            if arg.tab == StorageTabArg::Compare && app.state().read(cx).root_folders().len() < 2 {
                return Err(CommandError::Unavailable(
                    "Compare needs two open folders".to_owned(),
                ));
            }
            if dry_run {
                json!({ "would_switch_tab": arg.tab })
            } else {
                app.state()
                    .update(cx, |s, cx| s.set_folder_layout(FolderLayout::Storage, cx));
                let storage = app.stage_entity().read(cx).storage().clone();
                storage.update(cx, |st, cx| st.set_tab_from_arg(arg.tab, cx));
                json!({ "tab": arg.tab })
            }
        }
        "storage.set_chart_type" => {
            let arg: StorageChartParam = parse_params(params)?;
            if dry_run {
                json!({ "would_set_chart": arg.chart })
            } else {
                app.state()
                    .update(cx, |s, cx| s.set_folder_layout(FolderLayout::Storage, cx));
                let storage = app.stage_entity().read(cx).storage().clone();
                storage.update(cx, |st, cx| st.set_chart_from_arg(arg.chart, cx));
                json!({ "chart": arg.chart })
            }
        }
        "media.seek" => {
            let arg: SeekParam = parse_params(params)?;
            if dry_run {
                if !app.stage_entity().read(cx).has_active_media() {
                    return Err(CommandError::Unavailable(
                        "No audio or video file is currently playing on the stage".to_owned(),
                    ));
                }
                json!({ "would_seek_ms": arg.timestamp_ms })
            } else {
                let sought = app.stage_entity().update(cx, |stage, cx| {
                    stage.seek_active_media_ms(arg.timestamp_ms, cx)
                });
                if !sought {
                    return Err(CommandError::Unavailable(
                        "No audio or video file is currently playing on the stage".to_owned(),
                    ));
                }
                json!({ "seek_ms": arg.timestamp_ms })
            }
        }
        "media.stop" => {
            if dry_run {
                json!({ "would_stop": app.stage_entity().read(cx).has_active_media() })
            } else {
                let stopped = app
                    .stage_entity()
                    .update(cx, crate::stage::Stage::stop_active_media);
                json!({ "stopped": stopped })
            }
        }
        "media.toggle_auto_audition" => {
            if dry_run {
                json!({ "would_toggle_auto_audition": true })
            } else {
                app.stage_entity()
                    .update(cx, crate::stage::Stage::toggle_auto_audition);
                json!({ "toggled_auto_audition": true })
            }
        }
        "doc.find_text" => {
            let arg: FindTextParam = parse_params(params)?;
            if dry_run {
                if !app.stage_entity().read(cx).can_find_in_file() {
                    return Err(CommandError::Unavailable(
                        "Active stage view does not support in-file text find".to_owned(),
                    ));
                }
                json!({ "would_find_query": arg.query, "case_sensitive": arg.case_sensitive })
            } else {
                let opened = app.stage_entity().update(cx, |stage, cx| {
                    stage.open_find_with_query(&arg.query, arg.case_sensitive, window, cx)
                });
                if !opened {
                    return Err(CommandError::Unavailable(
                        "Active stage view does not support in-file text find".to_owned(),
                    ));
                }
                json!({ "query": arg.query, "case_sensitive": arg.case_sensitive })
            }
        }
        "index.get_status" => state_snapshot(app, cx, Some(&["indexes".to_owned()])),
        "index.toggle_pause" => {
            if dry_run {
                let currently_paused = app.explorer_entity().read(cx).indexing_paused();
                json!({ "would_set_automatic_indexing": currently_paused })
            } else {
                let automatic = app.explorer_entity().update(
                    cx,
                    crate::explorer_panel::ExplorerPanel::toggle_automatic_indexing,
                );
                json!({ "automatic_indexing": automatic })
            }
        }
        "index.set_resources" => {
            let arg: IndexingResourcesParam = parse_params(params)?;
            let resources = match arg.resources {
                IndexingResourcesArg::Low => search::IndexingResources::Low,
                IndexingResourcesArg::Balanced => search::IndexingResources::Balanced,
                IndexingResourcesArg::Max => search::IndexingResources::Max,
            };
            if dry_run {
                json!({ "would_set_indexing_resources": resources.id() })
            } else {
                app.explorer_entity().update(cx, |panel, cx| {
                    panel.select_indexing_resources(resources, cx);
                });
                json!({ "indexing_resources": resources.id() })
            }
        }
        "index.reindex_folder" => {
            let arg: PathParam = parse_params(params)?;
            let target = if enforce_workspace_bounds {
                validate_workspace_path(&arg.path, &open_roots, false)?
            } else {
                explorer::canonical(&arg.path).unwrap_or(arg.path)
            };
            if !app.explorer_entity().read(cx).can_reindex(&target, cx) {
                return Err(CommandError::Unavailable(format!(
                    "'{}' cannot be indexed now: the model is missing or indexing is paused",
                    target.display()
                )));
            }
            if dry_run {
                json!({ "would_reindex": target })
            } else {
                app.explorer_entity()
                    .update(cx, |panel, cx| panel.reindex_folder(&target, cx));
                json!({ "queued_reindex": target })
            }
        }
        "index.set_folder_policy" => {
            let arg: FolderPolicyParam = parse_params(params)?;
            let root = index_root(app, arg.root, &open_roots, enforce_workspace_bounds, cx)?;
            if dry_run {
                json!({ "would_update_root": root })
            } else {
                app.explorer_entity().update(cx, |panel, cx| {
                    if let Some(enabled) = arg.enabled {
                        panel.set_folder_enabled(&root, enabled, cx);
                    }
                    if let Some(v) = arg.images {
                        panel.set_folder_kind(&root, MediaKind::Image, v, cx);
                    }
                    if let Some(v) = arg.audio {
                        panel.set_folder_kind(&root, MediaKind::Audio, v, cx);
                    }
                    if let Some(v) = arg.video {
                        panel.set_folder_kind(&root, MediaKind::Video, v, cx);
                    }
                    if let Some(v) = arg.text {
                        panel.set_folder_kind(&root, MediaKind::Text, v, cx);
                    }
                });
                let updated = app.explorer_entity().read(cx).folder_policy(&root);
                json!({ "root": root, "policy": updated })
            }
        }
        "index.set_subfolder_excluded" => {
            let arg: SubfolderPolicyParam = parse_params(params)?;
            let root = index_root(app, arg.root, &open_roots, enforce_workspace_bounds, cx)?;
            let rel = FolderIndexPolicy::normalize_rel(&arg.relative_path).ok_or_else(|| {
                CommandError::InvalidParams(format!(
                    "'{}' is not a path inside the folder",
                    arg.relative_path
                ))
            })?;
            let policy = app.explorer_entity().read(cx).folder_policy(&root);
            if !arg.excluded
                && let Some(ancestor) = policy.excluding_ancestor(&rel).filter(|at| *at != rel)
            {
                return Err(CommandError::InvalidParams(format!(
                    "'{rel}' is inside '{ancestor}', which is excluded"
                )));
            }
            if dry_run {
                json!({
                    "root": root,
                    "relative_path": arg.relative_path,
                    "would_exclude": arg.excluded,
                })
            } else {
                app.explorer_entity().update(cx, |panel, cx| {
                    if arg.excluded {
                        panel.exclude_subfolder_from_index(&root, &rel, cx);
                    } else {
                        panel.include_subfolder_in_index(&root, &rel, cx);
                    }
                });
                json!({
                    "root": root,
                    "relative_path": arg.relative_path,
                    "excluded": arg.excluded,
                })
            }
        }
        "index.retry_issues" => {
            let arg: PathParam = parse_params(params)?;
            let root = index_root(app, arg.path, &open_roots, enforce_workspace_bounds, cx)?;
            if dry_run {
                json!({ "would_retry": root })
            } else {
                app.explorer_entity()
                    .update(cx, |panel, cx| panel.retry_folder_issues(&root, cx));
                json!({ "retrying": root })
            }
        }
        "shortcuts.list" => {
            let shortcuts = if cx.has_global::<KeymapState>() {
                cx.global::<KeymapState>().effective_shortcuts()
            } else {
                Vec::new()
            };
            json!({ "count": shortcuts.len(), "shortcuts": shortcuts })
        }
        "shortcuts.rebind" => {
            let arg: RebindShortcutParam = parse_params(params)?;
            if dry_run {
                let conflicts = match arg.keys.as_deref() {
                    Some(k) if cx.has_global::<KeymapState>() => cx
                        .global::<KeymapState>()
                        .detect_conflicts(&arg.command_id, k, arg.context.as_deref())?,
                    _ => Vec::new(),
                };
                json!({ "command_id": arg.command_id, "keys": arg.keys, "conflicts": conflicts })
            } else {
                let replaced = KeymapState::rebind_global(
                    &arg.command_id,
                    arg.keys.as_deref(),
                    arg.context.as_deref(),
                    arg.replace_conflicts,
                    cx,
                )?;
                crate::menus::reinstall(cx);
                cx.notify();
                json!({
                    "command_id": arg.command_id,
                    "keys": arg.keys,
                    "replaced_conflicts": replaced,
                })
            }
        }
        "shortcuts.reset" => {
            let arg: ResetShortcutParam = parse_params(params)?;
            if !dry_run {
                KeymapState::reset_global(arg.command_id.as_deref(), cx)?;
                crate::menus::reinstall(cx);
                cx.notify();
            }
            json!({ "reset": arg.command_id.as_deref().unwrap_or("all") })
        }
        "palette.open" => {
            let arg: OpenPaletteParam = parse_params(params).unwrap_or(OpenPaletteParam {
                mode: None,
                initial_query: None,
            });
            if dry_run {
                json!({ "would_open": true })
            } else {
                let mode = match arg.mode {
                    Some(PaletteModeArg::Files) => PaletteMode::QuickOpen,
                    Some(PaletteModeArg::Shortcuts) => PaletteMode::Shortcuts,
                    Some(PaletteModeArg::Commands) | None => PaletteMode::Commands,
                };
                app.open_command_palette(mode, arg.initial_query, window, cx);
                json!({ "opened": true })
            }
        }
        "mcp.get_status" => app.mcp_status_json(),
        _ => {
            let Some(action) = spec.build_gpui_action() else {
                return Err(CommandError::Unavailable(format!(
                    "Command '{id}' has no executable handler"
                )));
            };
            if dry_run {
                json!({ "would_dispatch": spec.id })
            } else {
                if !window.is_action_available(&*action, cx) {
                    warnings.push(format!(
                        "Action '{}' is not currently handled in the active focus context",
                        action.name()
                    ));
                }
                window.dispatch_action(action, cx);
                json!({ "dispatched": spec.id })
            }
        }
    };

    let delta = state_snapshot(
        app,
        cx,
        Some(&[
            "stage".to_owned(),
            "filter".to_owned(),
            "selection".to_owned(),
        ]),
    );
    Ok(CommandOutcome {
        ok: true,
        command_id: id.to_owned(),
        dry_run,
        result,
        state_delta: delta,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};
    use serde_json::{Value, json};

    use super::{CommandCaller, CommandError, execute};
    use crate::commands::registry::SafetyTier;
    use crate::testing::{Indexed, along};
    use crate::{AppView, FolderLayout};

    fn run(
        cx: &mut TestAppContext,
        handle: AnyWindowHandle,
        view: &Entity<AppView>,
        id: &str,
        params: Value,
    ) -> Result<Value, CommandError> {
        let caller = CommandCaller::Mcp {
            max_tier: SafetyTier::ReversibleFilesystem,
            dry_run: false,
        };
        let Ok(out) = cx.update_window(handle, |_, window, cx| {
            view.update(cx, |app, cx| execute(app, id, params, caller, window, cx))
        }) else {
            panic!("the window closed");
        };
        cx.run_until_parked();
        out.map(|outcome| outcome.result)
    }

    #[gpui_kit::test]
    fn index_commands_refuse_what_they_cannot_change(cx: &mut TestAppContext) {
        let indexed = Indexed::new(&[("sub/alpha.txt", along(0, 1, 1.0))]);
        let (handle, view) = indexed.open(cx, FolderLayout::Gallery);
        let root = &indexed.root;
        let sub = root.join("sub");

        for (id, params) in [
            (
                "index.set_folder_policy",
                json!({ "root": sub, "images": false }),
            ),
            ("index.retry_issues", json!({ "path": sub })),
            ("index.reindex_folder", json!({ "path": sub })),
            (
                "index.set_subfolder_excluded",
                json!({ "root": sub, "relative_path": "x", "excluded": true }),
            ),
            (
                "index.set_subfolder_excluded",
                json!({ "root": root, "relative_path": "../x", "excluded": true }),
            ),
        ] {
            let out = run(cx, handle, &view, id, params.clone());
            assert!(out.is_err(), "{id} {params} said {out:?}");
        }

        let excluded = |rel: &str, excluded: bool| json!({ "root": root, "relative_path": rel, "excluded": excluded });
        let id = "index.set_subfolder_excluded";
        run(cx, handle, &view, id, excluded("sub", true)).unwrap();
        run(cx, handle, &view, id, excluded("sub", true)).unwrap();
        run(cx, handle, &view, id, excluded("sub/deep", false)).unwrap_err();
        run(cx, handle, &view, id, excluded("sub", false)).unwrap();
        let policy = json!({ "root": root, "images": false });
        run(cx, handle, &view, "index.set_folder_policy", policy).unwrap();
        run(
            cx,
            handle,
            &view,
            "index.retry_issues",
            json!({ "path": root }),
        )
        .unwrap();
    }

    #[gpui_kit::test]
    fn set_indexing_resources_supports_dry_run_and_updates_status(cx: &mut TestAppContext) {
        let indexed = Indexed::new(&[("alpha.txt", along(0, 1, 1.0))]);
        let (handle, view) = indexed.open(cx, FolderLayout::Gallery);

        let before = run(cx, handle, &view, "index.get_status", json!({})).unwrap();
        assert_eq!(before["indexes"]["indexing_resources"], "balanced");

        let dry_caller = CommandCaller::Mcp {
            max_tier: SafetyTier::UiNavigation,
            dry_run: true,
        };
        let dry = cx
            .update_window(handle, |_, window, cx| {
                view.update(cx, |app, cx| {
                    execute(
                        app,
                        "index.set_resources",
                        json!({ "resources": "low" }),
                        dry_caller,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.result["would_set_indexing_resources"], "low");
        let after_dry = run(cx, handle, &view, "index.get_status", json!({})).unwrap();
        assert_eq!(after_dry["indexes"]["indexing_resources"], "balanced");

        let set_low = run(
            cx,
            handle,
            &view,
            "index.set_resources",
            json!({ "resources": "low" }),
        )
        .unwrap();
        assert_eq!(set_low["indexing_resources"], "low");
        let status_low = run(cx, handle, &view, "index.get_status", json!({})).unwrap();
        assert_eq!(status_low["indexes"]["indexing_resources"], "low");

        let set_max = run(
            cx,
            handle,
            &view,
            "index.set_resources",
            json!({ "resources": "max" }),
        )
        .unwrap();
        assert_eq!(set_max["indexing_resources"], "max");

        let invalid = run(
            cx,
            handle,
            &view,
            "index.set_resources",
            json!({ "resources": "turbo" }),
        );
        assert!(matches!(invalid, Err(CommandError::InvalidParams(_))));
    }

    #[gpui_kit::test]
    fn unchecking_a_partly_checked_folder_leaves_nothing_checked(cx: &mut TestAppContext) {
        let indexed = Indexed::new(&[
            ("sub/a.txt", along(0, 1, 1.0)),
            ("sub/b.txt", along(0, 1, 1.0)),
            ("sub/c.txt", along(0, 1, 1.0)),
        ]);
        let (handle, view) = indexed.open(cx, FolderLayout::Gallery);
        let sub = indexed.root.join("sub");
        let id = "selection.set_checked";
        let one = json!({ "paths": [sub.join("a.txt")], "checked": true });
        assert_eq!(
            run(cx, handle, &view, id, one).unwrap()["selected_count"],
            1
        );
        let folder = json!({ "paths": [sub], "checked": false });
        let out = run(cx, handle, &view, id, folder).unwrap();
        assert_eq!(out["selected_count"], 0);
        assert_eq!(out["changed"], 1);
    }

    #[cfg(unix)]
    #[test]
    fn validate_workspace_leaf_path_preserves_symlink_leaf_and_blocks_parent_escape() {
        use std::os::unix::fs::symlink;

        use super::{validate_workspace_leaf_path, validate_workspace_path};

        let root_dir = tempfile::tempdir().unwrap();
        let outside_dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(root_dir.path()).unwrap();
        let outside = explorer::canonical(outside_dir.path()).unwrap();

        let important = root.join("important.txt");
        let secret = outside.join("secret.txt");
        std::fs::write(&important, "keep me").unwrap();
        std::fs::write(&secret, "outside").unwrap();

        let link_inside = root.join("link_inside.txt");
        let link_outside = root.join("link_outside.txt");
        let dangling = root.join("dangling.txt");
        let escape_dir = root.join("escape_dir");
        symlink(&important, &link_inside).unwrap();
        symlink(&secret, &link_outside).unwrap();
        symlink(root.join("missing.txt"), &dangling).unwrap();
        symlink(&outside, &escape_dir).unwrap();

        assert_eq!(
            validate_workspace_leaf_path(&link_inside, std::slice::from_ref(&root)).unwrap(),
            link_inside
        );
        assert_eq!(
            validate_workspace_leaf_path(&dangling, std::slice::from_ref(&root)).unwrap(),
            dangling
        );
        assert_eq!(
            validate_workspace_leaf_path(&link_outside, std::slice::from_ref(&root)).unwrap(),
            link_outside
        );
        assert!(matches!(
            validate_workspace_leaf_path(
                &escape_dir.join("secret.txt"),
                std::slice::from_ref(&root)
            ),
            Err(CommandError::SecurityViolation(_))
        ));
        assert!(matches!(
            validate_workspace_path(&link_outside, std::slice::from_ref(&root), false),
            Err(CommandError::SecurityViolation(_))
        ));
    }

    #[gpui_kit::test]
    fn read_only_mcp_rejects_open_in_stage_for_search_and_find_similar(cx: &mut TestAppContext) {
        let indexed = Indexed::new(&[("alpha.txt", along(0, 1, 1.0))]);
        let (handle, view) = indexed.open(cx, FolderLayout::Gallery);
        let alpha = indexed.root.join("alpha.txt");
        let ro = CommandCaller::Mcp {
            max_tier: SafetyTier::ReadOnly,
            dry_run: false,
        };

        let query_denied = cx
            .update_window(handle, |_, window, cx| {
                view.update(cx, |app, cx| {
                    execute(
                        app,
                        "search.query",
                        json!({ "query": "alpha", "open_in_stage": true }),
                        ro,
                        window,
                        cx,
                    )
                })
            })
            .unwrap();
        assert!(matches!(
            query_denied,
            Err(CommandError::PermissionDenied(_))
        ));

        let similar_denied = cx
            .update_window(handle, |_, window, cx| {
                view.update(cx, |app, cx| {
                    execute(
                        app,
                        "search.find_similar",
                        json!({ "positive_paths": [alpha.clone()], "open_in_stage": true }),
                        ro,
                        window,
                        cx,
                    )
                })
            })
            .unwrap();
        assert!(matches!(
            similar_denied,
            Err(CommandError::PermissionDenied(_))
        ));

        let query_ok = cx
            .update_window(handle, |_, window, cx| {
                view.update(cx, |app, cx| {
                    execute(
                        app,
                        "search.query",
                        json!({ "query": "alpha", "open_in_stage": false }),
                        ro,
                        window,
                        cx,
                    )
                })
            })
            .unwrap();
        let _ok = query_ok.unwrap();
    }

    #[gpui_kit::test]
    fn find_similar_applies_multi_seeds_negatives_kind_and_text_steering(cx: &mut TestAppContext) {
        let indexed = Indexed::new(&[
            ("pos_a.txt", along(0, 3, 1.0)),
            ("pos_b.txt", along(2, 3, 1.0)),
            ("neg.txt", along(1, 3, 1.0)),
            ("match_text.txt", along(0, 2, 0.72)),
            ("match_image.png", along(0, 2, 0.72)),
            ("mixed_neg.txt", along(0, 1, 0.75)),
        ]);
        let (handle, view) = indexed.open(cx, FolderLayout::Gallery);
        let pos_a = indexed.root.join("pos_a.txt");
        let pos_b = indexed.root.join("pos_b.txt");
        let neg = indexed.root.join("neg.txt");
        let match_text = indexed.root.join("match_text.txt");
        let match_image = indexed.root.join("match_image.png");
        let mixed_neg = indexed.root.join("mixed_neg.txt");
        let caller = CommandCaller::Mcp {
            max_tier: SafetyTier::ReadOnly,
            dry_run: false,
        };
        let run_similar = |cx: &mut TestAppContext, params: Value| -> Vec<String> {
            let out = cx
                .update_window(handle, |_, window, cx| {
                    view.update(cx, |app, cx| {
                        execute(app, "search.find_similar", params, caller, window, cx)
                    })
                })
                .unwrap()
                .unwrap();
            out.result["results"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["path"].as_str().unwrap().to_owned())
                .collect()
        };

        let paths = run_similar(
            cx,
            json!({
                "positive_paths": [pos_a.clone(), pos_b.clone()],
                "negative_paths": [neg.clone()],
                "kind": "text",
                "limit": 10
            }),
        );
        assert_eq!(
            paths.first().map(String::as_str),
            Some(match_text.to_str().unwrap())
        );
        assert!(!paths.iter().any(|p| p == match_image.to_str().unwrap()));
        assert!(!paths.iter().any(|p| p == pos_a.to_str().unwrap()));
        assert!(!paths.iter().any(|p| p == pos_b.to_str().unwrap()));
        assert!(!paths.iter().any(|p| p == neg.to_str().unwrap()));
        assert!(!paths.iter().any(|p| p == mixed_neg.to_str().unwrap()));

        let img_paths = run_similar(
            cx,
            json!({ "positive_paths": [pos_a.clone()], "kind": "images", "limit": 10 }),
        );
        assert_eq!(img_paths, vec![match_image.to_string_lossy().into_owned()]);

        let steered = run_similar(
            cx,
            json!({ "positive_paths": [pos_a], "text": "match_text", "limit": 10 }),
        );
        assert_eq!(
            steered.first().map(String::as_str),
            Some(match_text.to_str().unwrap())
        );
    }

    #[gpui_kit::test]
    fn search_query_open_in_stage_carries_criteria_and_clipboard_actions_are_denied_for_mcp(
        cx: &mut TestAppContext,
    ) {
        let indexed = Indexed::new(&[("sub/target.txt", along(0, 1, 1.0))]);
        let (handle, view) = indexed.open(cx, FolderLayout::Gallery);
        let sub = indexed.root.join("sub");
        let full = CommandCaller::Mcp {
            max_tier: SafetyTier::ReversibleFilesystem,
            dry_run: false,
        };

        let paste_denied = cx
            .update_window(handle, |_, window, cx| {
                view.update(cx, |app, cx| {
                    execute(app, "file.paste", json!({}), full, window, cx)
                })
            })
            .unwrap();
        assert!(matches!(
            paste_denied,
            Err(CommandError::PermissionDenied(_))
        ));

        let move_here_denied = cx
            .update_window(handle, |_, window, cx| {
                view.update(cx, |app, cx| {
                    execute(app, "file.move_here", json!({}), full, window, cx)
                })
            })
            .unwrap();
        assert!(matches!(
            move_here_denied,
            Err(CommandError::PermissionDenied(_))
        ));

        let _opened = cx
            .update_window(handle, |_, window, cx| {
                view.update(cx, |app, cx| {
                    execute(
                        app,
                        "search.query",
                        json!({
                            "query": "target",
                            "folders": [sub.clone()],
                            "kind": "text",
                            "mode": "exact",
                            "sensitivity": "strict",
                            "open_in_stage": true
                        }),
                        full,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .unwrap();
        cx.run_until_parked();

        let (stage_view, recipe) = cx.read_entity(&view, |app, cx| {
            let state = app.state().read(cx);
            (state.stage_view(), state.search_recipe().clone())
        });
        assert_eq!(stage_view, crate::StageView::Search);
        assert_eq!(recipe.text, "target");
        assert_eq!(recipe.kind, explorer::KindFilter::Text);
        assert_eq!(recipe.options.mode, crate::search::SearchMode::Exact);
        assert_eq!(
            recipe.options.sensitivity,
            crate::search::Sensitivity::Strict
        );
        assert_eq!(recipe.scope, crate::search::SearchScope::Folder(sub));
    }

    #[gpui_kit::test]
    fn empty_workspace_mcp_search_and_out_of_workspace_undo_are_blocked(cx: &mut TestAppContext) {
        let indexed_a = Indexed::new(&[("secret_a.txt", along(0, 1, 1.0))]);
        let (handle, view) = indexed_a.open(cx, FolderLayout::Gallery);
        let original = indexed_a.root.join("secret_a.txt");
        let renamed = indexed_a.root.join("renamed_a.txt");

        let full = CommandCaller::Mcp {
            max_tier: SafetyTier::ReversibleFilesystem,
            dry_run: false,
        };
        let _renamed = cx
            .update_window(handle, |_, window, cx| {
                view.update(cx, |app, cx| {
                    execute(
                        app,
                        "file.rename_path",
                        json!({ "path": original.clone(), "new_name": "renamed_a.txt" }),
                        full,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .unwrap();
        cx.run_until_parked();
        assert!(renamed.exists());
        assert!(!original.exists());

        let _removed = cx
            .update_window(handle, |_, window, cx| {
                view.update(cx, |app, cx| {
                    execute(
                        app,
                        "workspace.remove_folder_path",
                        json!({ "path": indexed_a.root.clone() }),
                        full,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .unwrap();
        cx.run_until_parked();

        let search_denied = cx
            .update_window(handle, |_, window, cx| {
                view.update(cx, |app, cx| {
                    execute(
                        app,
                        "search.query",
                        json!({ "query": "secret_a" }),
                        CommandCaller::Mcp {
                            max_tier: SafetyTier::ReadOnly,
                            dry_run: false,
                        },
                        window,
                        cx,
                    )
                })
            })
            .unwrap();
        assert!(matches!(
            search_denied,
            Err(CommandError::SecurityViolation(_))
        ));

        let undo_denied = cx
            .update_window(handle, |_, window, cx| {
                view.update(cx, |app, cx| {
                    execute(app, "file.undo", json!({}), full, window, cx)
                })
            })
            .unwrap();
        assert!(matches!(
            undo_denied,
            Err(CommandError::SecurityViolation(_))
        ));
        assert!(renamed.exists());
        assert!(!original.exists());
    }

    #[gpui_kit::test]
    fn implicit_staged_standalone_file_is_blocked_for_mcp_metadata_and_related(
        cx: &mut TestAppContext,
    ) {
        use futures::FutureExt as _;
        use gpui_kit::{Bounds, WindowBounds, WindowOptions, point, px, size};

        let root_dir = tempfile::tempdir().unwrap();
        let outside_dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(root_dir.path()).unwrap();
        let standalone = explorer::canonical(outside_dir.path())
            .unwrap()
            .join("private.txt");
        std::fs::write(&standalone, "top secret").unwrap();

        let launch = crate::Launch::Folders(vec![root, standalone.clone()]);
        let opening = cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
            let bounds = Bounds::new(point(px(0.), px(0.)), size(px(1100.), px(720.)));
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..WindowOptions::default()
            };
            gpui_kit::open_window(options, cx, move |window, cx| {
                cx.new(|cx| AppView::with_session(launch, crate::Session::default(), window, cx))
            })
        });
        cx.run_until_parked();
        let (handle, view) = opening.now_or_never().unwrap().unwrap();

        cx.update_window(handle, |_, _, cx| {
            view.update(cx, |app, cx| {
                app.state().update(cx, |s, cx| {
                    let node = s.node_on_disk(&standalone).expect("standalone node");
                    s.navigate(node, cx);
                });
            });
        })
        .unwrap();
        cx.run_until_parked();

        let ro = CommandCaller::Mcp {
            max_tier: SafetyTier::ReadOnly,
            dry_run: false,
        };
        let meta_denied = cx
            .update_window(handle, |_, window, cx| {
                view.update(cx, |app, cx| {
                    execute(app, "inspector.get_metadata", json!({}), ro, window, cx)
                })
            })
            .unwrap();
        assert!(matches!(
            meta_denied,
            Err(CommandError::SecurityViolation(_))
        ));

        let related_denied = cx
            .update_window(handle, |_, window, cx| {
                view.update(cx, |app, cx| {
                    execute(app, "search.get_related", json!({}), ro, window, cx)
                })
            })
            .unwrap();
        assert!(matches!(
            related_denied,
            Err(CommandError::SecurityViolation(_))
        ));
    }

    #[cfg(unix)]
    #[gpui_kit::test]
    fn queued_mcp_batch_revalidates_symlink_swap_before_creating_folder(cx: &mut TestAppContext) {
        use std::os::unix::fs::symlink;

        let root_dir = tempfile::tempdir().unwrap();
        let outside_dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(root_dir.path()).unwrap();
        let outside = explorer::canonical(outside_dir.path()).unwrap();

        let target_dir = root.join("d");
        let stage_dir = root.join("stage");
        std::fs::create_dir(&target_dir).unwrap();
        std::fs::create_dir(&stage_dir).unwrap();
        let swap_link = stage_dir.join("d");
        symlink(&outside, &swap_link).unwrap();

        let (handle, view) = crate::testing::open_app(cx, root.clone(), crate::Session::default());
        let full = CommandCaller::Mcp {
            max_tier: SafetyTier::ReversibleFilesystem,
            dry_run: false,
        };

        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |app, cx| {
                let _r1 = execute(
                    app,
                    "file.rename_path",
                    json!({ "path": target_dir.clone(), "new_name": "old" }),
                    full,
                    window,
                    cx,
                )
                .unwrap();
                let _r2 = execute(
                    app,
                    "file.copy_paths",
                    json!({
                        "sources": [swap_link.clone()],
                        "destination": root.clone(),
                        "overwrite_policy": "replace"
                    }),
                    full,
                    window,
                    cx,
                )
                .unwrap();
                let _r3 = execute(
                    app,
                    "file.create_folder",
                    json!({ "parent": target_dir.clone(), "name": "escaped" }),
                    full,
                    window,
                    cx,
                )
                .unwrap();
            });
        })
        .unwrap();
        cx.run_until_parked();

        assert!(root.join("old").is_dir());
        assert!(
            std::fs::symlink_metadata(&target_dir)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            !outside.join("escaped").exists(),
            "queued create_folder must not escape through a symlink swapped in by an earlier step"
        );
    }

    #[gpui_kit::test]
    fn an_agent_may_change_only_the_letter_case_of_a_name(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        std::fs::write(root.join("readme.md"), "# hi").unwrap();
        let (handle, view) = crate::testing::open_app(cx, root.clone(), crate::Session::default());
        let rename = |cx: &mut TestAppContext, dry_run| {
            let agent = CommandCaller::Mcp {
                max_tier: SafetyTier::ReversibleFilesystem,
                dry_run,
            };
            let params = json!({ "path": root.join("readme.md"), "new_name": "README.md" });
            let outcome = cx.update_window(handle, |_, window, cx| {
                view.update(cx, |app, cx| {
                    execute(app, "file.rename_path", params, agent, window, cx)
                })
            });
            cx.run_until_parked();
            outcome.unwrap().unwrap().result
        };
        assert_eq!(rename(cx, true)["would_collide"], false);
        rename(cx, false);
        let names = std::fs::read_dir(&root).unwrap();
        let names: Vec<_> = names.map(|entry| entry.unwrap().file_name()).collect();
        assert_eq!(names, ["README.md"]);
    }

    #[gpui_kit::test]
    fn compare_needs_a_second_folder(cx: &mut TestAppContext) {
        let dirs = [(); 2].map(|()| tempfile::tempdir().unwrap());
        let [root, other] =
            [&dirs[0], &dirs[1]].map(|dir| explorer::canonical(dir.path()).unwrap());
        let (handle, view) = crate::testing::open_app(cx, root, crate::Session::default());
        let state = cx.read_entity(&view, |app, _| app.state().clone());
        let compare = |cx: &mut TestAppContext, dry_run| {
            let agent = CommandCaller::Mcp {
                max_tier: SafetyTier::ReversibleFilesystem,
                dry_run,
            };
            let outcome = cx.update_window(handle, |_, window, cx| {
                view.update(cx, |app, cx| {
                    let params = json!({ "tab": "compare" });
                    execute(app, "storage.switch_tab", params, agent, window, cx)
                })
            });
            cx.run_until_parked();
            outcome.unwrap()
        };
        let before = cx.read_entity(&state, |state, _| state.folder_layout());
        for dry_run in [true, false] {
            let refused = compare(cx, dry_run);
            assert!(matches!(refused, Err(CommandError::Unavailable(_))));
        }
        let layout = cx.read_entity(&state, |state, _| state.folder_layout());
        assert_eq!(layout, before);

        state.update(cx, |state, cx| {
            state.open_paths(vec![other], Vec::new(), cx);
        });
        cx.run_until_parked();
        assert_eq!(compare(cx, false).unwrap().result["tab"], "compare");
    }

    fn open_launch_window(
        cx: &mut TestAppContext,
        launch: crate::Launch,
    ) -> (AnyWindowHandle, Entity<AppView>) {
        use futures::FutureExt as _;
        use gpui_kit::{AppContext as _, Bounds, WindowBounds, WindowOptions, point, px, size};

        let opening = cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
            let bounds = Bounds::new(point(px(0.), px(0.)), size(px(1100.), px(720.)));
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..WindowOptions::default()
            };
            gpui_kit::open_window(options, cx, move |window, cx| {
                cx.new(|cx| AppView::with_session(launch, crate::Session::default(), window, cx))
            })
        });
        cx.run_until_parked();
        opening.now_or_never().unwrap().unwrap()
    }

    fn setup_saved_views_then_remove_first_folder(
        cx: &mut TestAppContext,
        handle: AnyWindowHandle,
        view: &Entity<AppView>,
        root_removed: &std::path::Path,
        seed_removed: std::path::PathBuf,
        seed_kept: &std::path::Path,
    ) -> (String, String, String) {
        let ui_mcp = CommandCaller::Mcp {
            max_tier: SafetyTier::UiNavigation,
            dry_run: false,
        };
        let ids = cx
            .update_window(handle, |_, window, cx| {
                view.update(cx, |app, cx| {
                    let _ = execute(
                        app,
                        "search.save_smart_view",
                        json!({ "name": "View Removed", "positive_paths": [seed_removed.clone()] }),
                        ui_mcp,
                        window,
                        cx,
                    )
                    .unwrap();
                    let _ = execute(
                        app,
                        "search.save_smart_view",
                        json!({ "name": "View Kept", "positive_paths": [seed_kept] }),
                        ui_mcp,
                        window,
                        cx,
                    )
                    .unwrap();
                    let concept_id = app.state().update(cx, |s, cx| {
                        s.save_concept(
                            crate::persist::SavedConcept {
                                id: String::new(),
                                name: "Concept Removed".to_owned(),
                                positives: vec![seed_removed],
                                ..crate::persist::SavedConcept::default()
                            },
                            cx,
                        )
                        .expect("saved concept")
                    });
                    let _ = execute(
                        app,
                        "workspace.remove_folder_path",
                        json!({ "path": root_removed }),
                        ui_mcp,
                        window,
                        cx,
                    )
                    .unwrap();
                    let state = app.state().read(cx);
                    let removed_view = state
                        .smart_views()
                        .iter()
                        .find(|v| v.name == "View Removed")
                        .unwrap()
                        .id
                        .clone();
                    let kept_view = state
                        .smart_views()
                        .iter()
                        .find(|v| v.name == "View Kept")
                        .unwrap()
                        .id
                        .clone();
                    (removed_view, kept_view, concept_id)
                })
            })
            .unwrap();
        cx.run_until_parked();
        ids
    }

    #[gpui_kit::test]
    fn mcp_open_smart_view_and_concept_reject_removed_folder_seeds(cx: &mut TestAppContext) {
        let dir_removed = tempfile::tempdir().unwrap();
        let dir_kept = tempfile::tempdir().unwrap();
        let root_removed = explorer::canonical(dir_removed.path()).unwrap();
        let root_kept = explorer::canonical(dir_kept.path()).unwrap();
        let seed_removed = root_removed.join("secret.txt");
        let seed_kept = root_kept.join("open.txt");
        std::fs::write(&seed_removed, "folder a").unwrap();
        std::fs::write(&seed_kept, "folder b").unwrap();

        let (handle, view) = open_launch_window(
            cx,
            crate::Launch::Folders(vec![root_removed.clone(), root_kept]),
        );
        let (removed_view_id, kept_view_id, removed_concept_id) =
            setup_saved_views_then_remove_first_folder(
                cx,
                handle,
                &view,
                &root_removed,
                seed_removed,
                &seed_kept,
            );
        let ui_mcp = CommandCaller::Mcp {
            max_tier: SafetyTier::UiNavigation,
            dry_run: false,
        };
        let ui_mcp_dry = CommandCaller::Mcp {
            max_tier: SafetyTier::UiNavigation,
            dry_run: true,
        };

        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |app, cx| {
                for caller in [ui_mcp_dry, ui_mcp] {
                    let sv_err = execute(
                        app,
                        "search.open_smart_view",
                        json!({ "id_or_name": removed_view_id.clone() }),
                        caller,
                        window,
                        cx,
                    );
                    assert!(matches!(sv_err, Err(CommandError::SecurityViolation(_))));
                    let c_err = execute(
                        app,
                        "search.open_concept",
                        json!({ "id_or_name": removed_concept_id.clone() }),
                        caller,
                        window,
                        cx,
                    );
                    assert!(matches!(c_err, Err(CommandError::SecurityViolation(_))));
                }
                assert_ne!(app.state().read(cx).stage_view(), crate::StageView::Search);

                execute(
                    app,
                    "search.open_smart_view",
                    json!({ "id_or_name": kept_view_id }),
                    ui_mcp,
                    window,
                    cx,
                )
                .unwrap();
                assert_eq!(app.state().read(cx).stage_view(), crate::StageView::Search);
                execute(
                    app,
                    "search.open_smart_view",
                    json!({ "id_or_name": removed_view_id }),
                    CommandCaller::Ui,
                    window,
                    cx,
                )
                .unwrap();
                execute(
                    app,
                    "search.open_concept",
                    json!({ "id_or_name": removed_concept_id }),
                    CommandCaller::Ui,
                    window,
                    cx,
                )
                .unwrap();
            });
        })
        .unwrap();
    }
}

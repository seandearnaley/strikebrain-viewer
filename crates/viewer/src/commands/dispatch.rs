use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use explorer::{Direction, KindFilter, SizeMetric, Sort, SortKey, StorageFilter, scan_storage};
use gpui_kit::{App, Context, Window};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::frecency::FrecencyState;
use super::keymap::KeymapState;
use super::palette::PaletteMode;
use super::params::{
    AppearanceArg, AppearanceParam, CompareFoldersParam, CompassAxesParam, ConflictPolicyArg,
    FilterKindParam, FilterQueryParam, FindSimilarParam, FindTextParam, FocusPaneParam,
    FolderLayoutArg, FolderLayoutParam, FolderPolicyParam, IdOrNameParam, KindArg, NewFolderParam,
    OpenPaletteParam, OptionalPathParam, PaletteModeArg, PathParam, PathsParam,
    RebindShortcutParam, RelatedParam, RenameParam, ResetShortcutParam, SaveSmartViewParam,
    SearchModeArg, SearchQueryParam, SeekParam, SelectionPathsParam, SensitivityArg,
    SortDirectionArg, SortKeyArg, SortParam, StorageChartParam, StorageTabParam,
    SubfolderPolicyParam, TileCropArg, TileCropParam, TileSizeParam, TransferParam, UndoParam,
};
use super::registry::{CommandRegistry, SafetyTier};
use crate::app::AppView;
use crate::file_ops::{self, ConflictPolicy, UndoId};
use crate::metadata::{self, FileMetadata, MediaDetail};
use crate::persist::{SavedSeed, SavedSmartView};
use crate::search::cli::{CliSearchArgs, execute_cli_search};
use crate::search::{self, MediaKind, SearchMode, SeedPolarity, SeedTerm, Sensitivity};
use crate::state::{AppState, FolderLayout, TileCrop};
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
    Ok(resolved)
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
                "appearance": format!("{:?}", app.appearance()).to_ascii_lowercase(),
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
            let removed = app.state().update(cx, |s, cx| {
                if let Some(node) = s.node_on_disk(&target)
                    && s.is_folder_row(node)
                {
                    s.remove_folder(node, cx);
                    true
                } else {
                    false
                }
            });
            if !removed {
                return Err(CommandError::Unavailable(format!(
                    "Folder '{}' is not a top-level sidebar root",
                    target.display()
                )));
            }
            json!({ "removed": target })
        }
        "nav.open_path" => {
            let arg: PathParam = parse_params(params)?;
            let target = if enforce_workspace_bounds {
                validate_workspace_path(&arg.path, &open_roots, false)?
            } else {
                explorer::canonical(&arg.path).unwrap_or(arg.path)
            };
            let found = app.state().update(cx, |s, cx| {
                if let Some(node) = s.node_on_disk(&target) {
                    s.navigate(node, cx);
                    true
                } else {
                    false
                }
            });
            if !found {
                return Err(CommandError::Unavailable(format!(
                    "Path '{}' is not listed in the active workspace tree",
                    target.display()
                )));
            }
            json!({ "opened": target })
        }
        "nav.focus_pane" => {
            let arg: FocusPaneParam = parse_params(params)?;
            app.focus_pane_by_arg(arg.pane, window, cx);
            json!({ "focused": arg.pane })
        }
        "nav.expand_subtree" | "nav.collapse_subtree" => {
            let arg: PathParam = parse_params(params)?;
            let target = if enforce_workspace_bounds {
                validate_workspace_path(&arg.path, &open_roots, false)?
            } else {
                explorer::canonical(&arg.path).unwrap_or(arg.path)
            };
            let expand = id == "nav.expand_subtree";
            let ok = app.state().update(cx, |s, cx| {
                if let Some(node) = s.node_on_disk(&target) {
                    if expand {
                        s.expand_subtree(node, cx);
                    } else {
                        s.collapse_subtree(node, cx);
                    }
                    true
                } else {
                    false
                }
            });
            if !ok {
                return Err(CommandError::Unavailable(format!(
                    "Directory '{}' is not in the workspace tree",
                    target.display()
                )));
            }
            json!({ "path": target, "expanded": expand })
        }
        "view.set_folder_layout" => {
            let arg: FolderLayoutParam = parse_params(params)?;
            let layout = match arg.layout {
                FolderLayoutArg::Gallery => FolderLayout::Gallery,
                FolderLayoutArg::List => FolderLayout::List,
                FolderLayoutArg::Storage => FolderLayout::Storage,
                FolderLayoutArg::Atlas => FolderLayout::Atlas,
            };
            app.state()
                .update(cx, |s, cx| s.set_folder_layout(layout, cx));
            json!({ "folder_layout": layout })
        }
        "view.set_appearance" => {
            let arg: AppearanceParam = parse_params(params)?;
            let appearance = match arg.appearance {
                AppearanceArg::System => Appearance::System,
                AppearanceArg::Light => Appearance::Light,
                AppearanceArg::Dark => Appearance::Dark,
            };
            app.set_appearance_pref(appearance, window, cx);
            json!({ "appearance": arg.appearance })
        }
        "view.set_tile_size" => {
            let arg: TileSizeParam = parse_params(params)?;
            app.state()
                .update(cx, |s, cx| s.set_tile_size(arg.pixels, cx));
            let actual = app.state().read(cx).tile_size();
            json!({ "tile_size": actual })
        }
        "view.set_tile_crop" => {
            let arg: TileCropParam = parse_params(params)?;
            let wanted = match arg.crop {
                TileCropArg::Fit => TileCrop::Fit,
                TileCropArg::Fill => TileCrop::Fill,
            };
            app.state().update(cx, |s, cx| {
                if s.tile_crop() != wanted {
                    s.toggle_tile_crop(cx);
                }
            });
            json!({ "tile_crop": wanted })
        }
        "filter.set_query" => {
            let arg: FilterQueryParam = parse_params(params)?;
            app.state()
                .update(cx, |s, cx| s.set_query_external(&arg.query, cx));
            json!({ "query": arg.query })
        }
        "filter.set_kind" => {
            let arg: FilterKindParam = parse_params(params)?;
            app.state()
                .update(cx, |s, cx| s.set_kind(map_kind(arg.kind), cx));
            json!({ "kind": arg.kind })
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
            app.state().update(cx, |s, cx| s.set_sort(next, cx));
            json!({
                "key": arg.key,
                "direction": format!("{:?}", next.direction).to_ascii_lowercase(),
            })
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
            let updated = app.state().update(cx, |s, cx| {
                if arg.replace {
                    s.clear_selection(cx);
                }
                let mut changed = 0_usize;
                for path in &resolved {
                    if let Some(node) = s.node_on_disk(path) {
                        let currently_on = s
                            .explorer()
                            .and_then(|e| {
                                Some(e.check(e.tree().node(node)?) == explorer::Check::On)
                            })
                            .unwrap_or(false);
                        if currently_on != arg.checked {
                            s.toggle_check(node, cx);
                            changed += 1;
                        }
                    }
                }
                changed
            });
            json!({
                "changed": updated,
                "selected_count": app.state().read(cx).selected_count(),
            })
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
        "file.move_to_trash" => {
            if params.is_object() && params.get("paths").is_some() {
                let arg: PathsParam = parse_params(params)?;
                let mut validated = Vec::with_capacity(arg.paths.len());
                for p in &arg.paths {
                    let canon = if enforce_workspace_bounds {
                        validate_workspace_path(p, &open_roots, false)?
                    } else {
                        explorer::canonical(p).unwrap_or_else(|_| p.clone())
                    };
                    if app.state().read(cx).is_top_level_path(&canon) {
                        return Err(CommandError::SecurityViolation(format!(
                            "Refusing to trash top-level workspace root: {}",
                            canon.display()
                        )));
                    }
                    validated.push(canon);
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
                    app.enqueue_programmatic_trash(validated.clone(), window, cx);
                    if enforce_workspace_bounds {
                        AppView::push_agent_notice(
                            format!("Agent moved {} item(s) to Trash", validated.len()),
                            window,
                            cx,
                        );
                    }
                    json!({ "queued_trash": validated })
                }
            } else if let Some(action) = spec.build_gpui_action() {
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
                let canon = if enforce_workspace_bounds {
                    validate_workspace_path(p, &open_roots, false)?
                } else {
                    explorer::canonical(p).unwrap_or_else(|_| p.clone())
                };
                if is_move && app.state().read(cx).is_top_level_path(&canon) {
                    return Err(CommandError::SecurityViolation(format!(
                        "Refusing to move top-level workspace root: {}",
                        canon.display()
                    )));
                }
                if file_ops::is_same_or_descendant(&canon, &dest) {
                    return Err(CommandError::InvalidParams(format!(
                        "Cannot transfer '{}' into itself or a descendant",
                        canon.display()
                    )));
                }
                sources.push(canon);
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
                    window,
                    cx,
                );
                if enforce_workspace_bounds {
                    let verb = if is_move { "moved" } else { "copied" };
                    AppView::push_agent_notice(
                        format!("Agent {verb} {} item(s)", sources.len()),
                        window,
                        cx,
                    );
                }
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
                validate_workspace_path(&arg.path, &open_roots, false)?
            } else {
                explorer::canonical(&arg.path).unwrap_or(arg.path)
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
            let collision = dest != target && file_ops::path_exists_no_follow(&dest);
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
                app.enqueue_programmatic_rename(target.clone(), valid_name.clone(), window, cx);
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
            if dry_run {
                json!({
                    "parent": parent,
                    "name": folder_name,
                    "would_create": created_path,
                    "exists": file_ops::path_exists_no_follow(&created_path),
                })
            } else {
                let (created_path, _) = file_ops::create_folder(&parent, &folder_name)
                    .map_err(|err| CommandError::ExecutionFailed(err.to_string()))?;
                app.state().update(cx, |s, cx| {
                    s.refresh_affected_paths(
                        std::slice::from_ref(&parent),
                        Some(created_path.clone()),
                        cx,
                    );
                });
                json!({ "created": created_path })
            }
        }
        "file.undo" => {
            let undo_id = if params.is_object() && params.get("undo_id").is_some() {
                let arg: UndoParam = parse_params(params)?;
                arg.undo_id.map(UndoId::from_raw)
            } else {
                None
            };
            if dry_run {
                json!({ "would_undo": undo_id.map(UndoId::raw) })
            } else {
                app.enqueue_programmatic_undo(undo_id, window, cx);
                json!({ "queued_undo": true })
            }
        }
        "search.query" => {
            let arg: SearchQueryParam = parse_params(params)?;
            let folders = if arg.folders.is_empty() {
                open_roots.clone()
            } else if enforce_workspace_bounds {
                arg.folders
                    .iter()
                    .map(|p| validate_workspace_path(p, &open_roots, false))
                    .collect::<Result<Vec<_>, _>>()?
            } else {
                arg.folders.clone()
            };
            let cli_args = CliSearchArgs {
                folders,
                kind: arg.kind.map_or(KindFilter::All, map_kind),
                mode: arg.mode.map_or(SearchMode::Hybrid, map_search_mode),
                sensitivity: arg
                    .sensitivity
                    .map_or(Sensitivity::Balanced, map_sensitivity),
                limit: arg.limit.unwrap_or(20).clamp(1, 200),
                query: arg.query.clone(),
            };
            let store_dir = app.explorer_entity().read(cx).search_store();
            let (output, _) = execute_cli_search(
                &cli_args,
                store_dir.as_deref(),
                None,
                search::backend::encode_query_read_only,
            );
            if arg.open_in_stage {
                app.state().update(cx, AppState::open_search);
            }
            serde_json::to_value(output)
                .map_err(|err| CommandError::ExecutionFailed(err.to_string()))?
        }
        "search.find_similar" => {
            let arg: FindSimilarParam = parse_params(params)?;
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
            if arg.open_in_stage || matches!(caller, CommandCaller::Ui) {
                app.state()
                    .update(cx, |s, cx| s.find_similar_with_seeds(seeds.clone(), cx));
            }
            let panel = app.explorer_entity().read(cx);
            let store = panel.search_store();
            let profile = panel.search_settings().profile;
            let limit = arg.limit.unwrap_or(20).clamp(1, 100);
            let mut hits_json = Vec::new();
            if let Some(store_dir) = store.as_deref()
                && let Some(first_pos) = arg.positive_paths.first()
            {
                let first_canon =
                    explorer::canonical(first_pos).unwrap_or_else(|_| first_pos.clone());
                let related = search::slab_cache::related_hits(
                    store_dir,
                    profile,
                    &open_roots,
                    &first_canon,
                    Sensitivity::Balanced.similar_min_score(),
                    limit,
                )
                .unwrap_or_default();
                for hit in related {
                    hits_json.push(json!({
                        "path": hit.path,
                        "kind": format!("{:?}", hit.kind).to_ascii_lowercase(),
                        "similarity_pct": hit.provenance.score_pct,
                    }));
                }
            }
            json!({
                "opened_in_stage": arg.open_in_stage || matches!(caller, CommandCaller::Ui),
                "seed_count": seeds.len(),
                "results": hits_json,
            })
        }
        "search.get_related" => {
            let arg: RelatedParam = parse_params(params)?;
            let target = match arg.path {
                Some(p) => {
                    if enforce_workspace_bounds {
                        validate_workspace_path(&p, &open_roots, false)?
                    } else {
                        explorer::canonical(&p).unwrap_or(p)
                    }
                }
                None => app
                    .state()
                    .read(cx)
                    .current_node()
                    .map(|(e, id)| e.tree().abs_path(id))
                    .ok_or_else(|| {
                        CommandError::Unavailable("No file is currently staged".to_owned())
                    })?,
            };
            let panel = app.explorer_entity().read(cx);
            let Some(store_dir) = panel.search_store() else {
                return Err(CommandError::Unavailable(
                    "Search index store is not configured".to_owned(),
                ));
            };
            let profile = panel.search_settings().profile;
            let limit = arg.limit.unwrap_or(12).clamp(1, 50);
            let hits = search::slab_cache::related_hits(
                &store_dir,
                profile,
                &open_roots,
                &target,
                Sensitivity::Balanced.similar_min_score(),
                limit,
            )
            .unwrap_or_default();
            json!({
                "target": target,
                "neighbors": hits.into_iter().map(|h| json!({
                    "path": h.path,
                    "kind": format!("{:?}", h.kind).to_ascii_lowercase(),
                    "similarity_pct": h.provenance.score_pct,
                })).collect::<Vec<_>>(),
            })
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
            app.state()
                .update(cx, |s, cx| s.open_smart_view(&id_found, cx));
            json!({ "opened_smart_view": id_found })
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
            app.state().update(cx, |s, cx| s.pin_smart_view(view, cx));
            json!({ "saved": arg.name })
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
            app.state()
                .update(cx, |s, cx| s.unpin_smart_view(&id_found, cx));
            json!({ "deleted_smart_view": id_found })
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
            app.state()
                .update(cx, |s, cx| s.open_concept(&id_found, cx));
            json!({ "opened_concept": id_found })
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
            app.state()
                .update(cx, |s, cx| s.delete_concept(&id_found, cx));
            json!({ "deleted_concept": id_found })
        }
        "atlas.set_compass_axes" => {
            let arg: CompassAxesParam = parse_params(params)?;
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
        "atlas.clear_compass" => {
            let atlas = app.stage_entity().read(cx).atlas().clone();
            atlas.update(cx, crate::stage::AtlasView::clear_compass);
            json!({ "compass_cleared": true })
        }
        "storage.switch_tab" => {
            let arg: StorageTabParam = parse_params(params)?;
            app.state()
                .update(cx, |s, cx| s.set_folder_layout(FolderLayout::Storage, cx));
            let storage = app.stage_entity().read(cx).storage().clone();
            storage.update(cx, |st, cx| st.set_tab_from_arg(arg.tab, cx));
            json!({ "tab": arg.tab })
        }
        "storage.set_chart_type" => {
            let arg: StorageChartParam = parse_params(params)?;
            app.state()
                .update(cx, |s, cx| s.set_folder_layout(FolderLayout::Storage, cx));
            let storage = app.stage_entity().read(cx).storage().clone();
            storage.update(cx, |st, cx| st.set_chart_from_arg(arg.chart, cx));
            json!({ "chart": arg.chart })
        }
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
            let stop = AtomicBool::new(false);
            let report = scan_storage(&target, &stop, None)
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
            json!({
                "folder": target,
                "logical_bytes": root.size.logical,
                "allocated_bytes": root.size.allocated,
                "file_count": root.files,
                "dir_count": root.folders,
                "unreadable_entries": report.unreadable_count(),
                "top_extensions": top_extensions,
                "top_files": top_files,
            })
        }
        "storage.compare_folders" => {
            let arg: CompareFoldersParam = parse_params(params)?;
            let a = if enforce_workspace_bounds {
                validate_workspace_path(&arg.folder_a, &open_roots, false)?
            } else {
                explorer::canonical(&arg.folder_a).unwrap_or(arg.folder_a)
            };
            let b = if enforce_workspace_bounds {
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
            let items_a =
                search::slab_cache::centroids_for_scope(&store_dir, profile, &open_roots, &a)
                    .map_err(|err| CommandError::ExecutionFailed(err.to_string()))?;
            let items_b =
                search::slab_cache::centroids_for_scope(&store_dir, profile, &open_roots, &b)
                    .map_err(|err| CommandError::ExecutionFailed(err.to_string()))?;
            if items_a.is_empty() || items_b.is_empty() {
                return Err(CommandError::Unavailable(
                    "Both folders must have indexed embeddings to compare semantically".to_owned(),
                ));
            }
            let stop = AtomicBool::new(false);
            let diff = search::diff::compare_folder_centroids(a, &items_a, b, &items_b, 10, &stop)
                .ok_or_else(|| CommandError::ExecutionFailed("Comparison cancelled".to_owned()))?;
            json!({
                "folder_a": diff.folder_a,
                "folder_b": diff.folder_b,
                "overlap_pct": diff.overlap_pct,
                "gaps_in_b_total": diff.gaps_in_b.total,
                "gaps_in_a_total": diff.gaps_in_a.total,
                "least_like_in_b": diff.gaps_in_b.least_like.iter().map(|i| json!({"path": i.path, "score": i.score})).collect::<Vec<_>>(),
                "least_like_in_a": diff.gaps_in_a.least_like.iter().map(|i| json!({"path": i.path, "score": i.score})).collect::<Vec<_>>(),
            })
        }
        "media.seek" => {
            let arg: SeekParam = parse_params(params)?;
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
        "media.stop" => {
            let stopped = app
                .stage_entity()
                .update(cx, crate::stage::Stage::stop_active_media);
            json!({ "stopped": stopped })
        }
        "media.toggle_auto_audition" => {
            app.stage_entity()
                .update(cx, crate::stage::Stage::toggle_auto_audition);
            json!({ "toggled_auto_audition": true })
        }
        "doc.find_text" => {
            let arg: FindTextParam = parse_params(params)?;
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
        "inspector.get_metadata" => {
            let arg: OptionalPathParam = parse_params(params)?;
            let target = match arg.path {
                Some(p) => {
                    if enforce_workspace_bounds {
                        validate_workspace_path(&p, &open_roots, false)?
                    } else {
                        explorer::canonical(&p).unwrap_or(p)
                    }
                }
                None => app
                    .state()
                    .read(cx)
                    .current_node()
                    .map(|(e, id)| e.tree().abs_path(id))
                    .ok_or_else(|| {
                        CommandError::Unavailable("No file is currently staged".to_owned())
                    })?,
            };
            let stop = AtomicBool::new(false);
            let meta = metadata::inspect_file(&target, &stop).ok_or_else(|| {
                CommandError::Unavailable(format!(
                    "Could not inspect metadata for '{}'",
                    target.display()
                ))
            })?;
            metadata_to_json(&meta)
        }
        "index.get_status" => state_snapshot(app, cx, Some(&["indexes".to_owned()])),
        "index.toggle_pause" => {
            let automatic = app.explorer_entity().update(
                cx,
                crate::explorer_panel::ExplorerPanel::toggle_automatic_indexing,
            );
            json!({ "automatic_indexing": automatic })
        }
        "index.reindex_folder" => {
            let arg: PathParam = parse_params(params)?;
            let target = if enforce_workspace_bounds {
                validate_workspace_path(&arg.path, &open_roots, false)?
            } else {
                explorer::canonical(&arg.path).unwrap_or(arg.path)
            };
            app.explorer_entity()
                .update(cx, |panel, cx| panel.reindex_folder(&target, cx));
            json!({ "queued_reindex": target })
        }
        "index.set_folder_policy" => {
            let arg: FolderPolicyParam = parse_params(params)?;
            let root = if enforce_workspace_bounds {
                validate_workspace_path(&arg.root, &open_roots, false)?
            } else {
                explorer::canonical(&arg.root).unwrap_or(arg.root)
            };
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
        "index.set_subfolder_excluded" => {
            let arg: SubfolderPolicyParam = parse_params(params)?;
            let root = if enforce_workspace_bounds {
                validate_workspace_path(&arg.root, &open_roots, false)?
            } else {
                explorer::canonical(&arg.root).unwrap_or(arg.root)
            };
            app.explorer_entity().update(cx, |panel, cx| {
                if arg.excluded {
                    panel.exclude_subfolder_from_index(&root, &arg.relative_path, cx);
                } else {
                    panel.include_subfolder_in_index(&root, &arg.relative_path, cx);
                }
            });
            json!({
                "root": root,
                "relative_path": arg.relative_path,
                "excluded": arg.excluded,
            })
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
                None => open_roots.clone(),
            };
            let mut all_issues = Vec::new();
            if let Ok(issues) = search::read_all_issues(&store_dir, profile) {
                for issue in issues
                    .into_iter()
                    .filter(|i| targets.contains(&i.root))
                    .take(100)
                {
                    all_issues.push(json!({
                        "root": issue.root,
                        "path": issue.rel_path,
                        "severity": issue.severity.label().to_ascii_lowercase(),
                        "category": issue.category.label(),
                        "summary": issue.summary,
                        "detail": issue.detail,
                    }));
                }
            }
            json!({ "count": all_issues.len(), "issues": all_issues })
        }
        "index.retry_issues" => {
            let arg: PathParam = parse_params(params)?;
            let root = if enforce_workspace_bounds {
                validate_workspace_path(&arg.path, &open_roots, false)?
            } else {
                explorer::canonical(&arg.path).unwrap_or(arg.path)
            };
            app.explorer_entity()
                .update(cx, |panel, cx| panel.retry_folder_issues(&root, cx));
            json!({ "retrying": root })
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
                        .detect_conflicts(&arg.command_id, k, arg.context.as_deref())
                        .map_err(|e| CommandError::InvalidParams(e.to_string()))?,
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
                )
                .map_err(|e| CommandError::InvalidParams(e.to_string()))?;
                app.sync_menus_now(cx);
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
                KeymapState::reset_global(arg.command_id.as_deref(), cx);
                app.sync_menus_now(cx);
            }
            json!({ "reset": arg.command_id.as_deref().unwrap_or("all") })
        }
        "palette.open" => {
            let arg: OpenPaletteParam = parse_params(params).unwrap_or(OpenPaletteParam {
                mode: None,
                initial_query: None,
            });
            let mode = match arg.mode {
                Some(PaletteModeArg::Files) => PaletteMode::QuickOpen,
                Some(PaletteModeArg::Shortcuts) => PaletteMode::Shortcuts,
                Some(PaletteModeArg::Commands) | None => PaletteMode::Commands,
            };
            app.open_command_palette(mode, arg.initial_query, window, cx);
            json!({ "opened": true })
        }
        "mcp.get_status" => app.mcp_status_json(cx),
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
